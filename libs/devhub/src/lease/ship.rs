//! Shipping a lane's tree to a lease's work dir over the devhub link (no ssh, no rsync: the same
//! on Linux, macOS and Windows nodes).
//!
//! The client sends a manifest (`path \t size \t mtime µs \t x` lines, in batches) to
//! `ship-have`; the node answers which entries it does not hold as they are (a regular file of
//! that size and mtime, and on Unix that executable bit). The client sends each miss in chunks to
//! `ship-put` (written to `<path>.devhub-part`, renamed into place with the source's mode after
//! its last byte, and the NODE's time as its mtime, as a `git checkout` write: a source mtime
//! older than the node's build artifacts made its cargo keep them, and build loaders from old
//! sources). The node remembers the source's size and mtime of what it wrote, and the stat of the
//! file it wrote, so `ship-have` still knows a file it holds as the source has it; and symlinks to `ship-link` (Unix nodes); then `ship-done` names
//! the complete shipped set, deletions and pinned base blobs. Tree leases undo these paths at
//! release. Overlay leases keep exactly that set under the lane's edits folder: stale files go,
//! each lease stages its transfer before publishing (equal-pin leases can ship concurrently);
//! deletions become `.makepad-run-deleted`, and `.makepad-run-edits` records base blobs (`new`
//! for additions). Live saves use the same complete set. Up to [`WINDOW`] requests
//! are in flight on one routed channel per service.

use makepad_remote::conn::Event;
use makepad_remote::link::Client;
use makepad_git::{ObjectId, ObjectKind, PackInputObject};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Paths that never leave their machine in a ship, whoever asks: agent configuration (`.claude`),
/// build output (`target`, `__pycache__`), at any depth, an atomic write's temp file, and `local/`
/// at the root of makepad or of a nested repository (`apps/<name>/local`, [`crate::nested`]).
/// Files git ignores are not in a dirty set to begin with, but a nested repository does not share
/// the root's `.gitignore`, so this holds for it too.
pub fn never_ships(path: &str) -> bool {
    let rel = path.strip_prefix("apps/").and_then(|r| r.split_once('/')).map_or(path, |(_, rest)| rest);
    path == "local" || path.starts_with("local/") || rel == "local" || rel.starts_with("local/") || never_ships_named(path)
}

/// The first path that the command `cmd`, run in `cwd` (relative to the tree `root`), names that is
/// here but that its box will not have: one under `local/` ([`never_ships`]) that no `also` path
/// (`DEVHUB_ALSO`) covers. Its words are split as a shell's are, a `-c` text's and `--flag=path`
/// included, and `\` reads as `/`. Such a run starts on its box and finds nothing there: a timed
/// lease's PowerShell script in the lane's git-ignored `local/` never reached the Windows box, and
/// the drained box was spent for nothing (L1864458, 11-26).
pub fn named_unshipped(root: &Path, cwd: &str, cmd: &[String], also: &[String]) -> Option<String> {
    let covered = |p: &str| also.iter().map(|a| a.trim_end_matches('/')).any(|a| p == a || p.strip_prefix(a).is_some_and(|r| r.starts_with('/')));
    let words = cmd.iter().flat_map(|a| a.split(|c: char| c.is_whitespace() || "'\"`;|&()<>=,".contains(c)));
    // (an absolute path into the tree reads as the same path in it)
    let top = root.to_string_lossy().replace('\\', "/");
    words.filter(|w| !w.is_empty() && !w.starts_with('-')).find_map(|w| {
        let w = w.replace('\\', "/");
        let (w, absolute) = match w.strip_prefix(top.trim_end_matches('/')).and_then(|r| r.strip_prefix('/')) { Some(r) => (r, true), None => (w.as_str(), false) };
        let w = w.trim_start_matches("./").trim_end_matches('/');
        let rel = match (absolute, cwd.trim_end_matches('/')) { (true, _) | (_, "" | ".") => w.to_string(), (_, dir) => format!("{dir}/{w}") };
        (w.contains('/') && inside(&rel) && never_ships(&rel) && !never_ships_named(&rel) && !covered(&rel) && root.join(&rel).exists()).then_some(rel)
    })
}

/// The refusal of a run whose command names `path` ([`named_unshipped`]).
pub fn unshipped_refusal(path: &str) -> String {
    format!("the command names {path}, which its box will not have: `local/` ships only when DEVHUB_ALSO names it (DEVHUB_ALSO={path}); nothing was asked")
}

/// Why a run at `rev` alone (`--rev`) refuses the `tracked` files its `DEVHUB_ALSO` paths hold: it
/// runs exactly those commits. The worktree's copies of such files went on top of R, so a bench
/// lease's tree held work's copy of one file beside the lane's copy of another (11-24), which
/// neither revision was; ignoring them instead would run what the caller did not ask for. Files R
/// does not track (a bench script in `local/`) change none of R's and ship ([`tracked_at_pin`]).
pub fn also_with_rev(tracked: &[String], rev: &str) -> String {
    format!("DEVHUB_ALSO names {}, which --rev {rev} tracks: a --rev run is those commits alone, never the worktree's copies of their files; commit the changes into the revision, or take the files out of DEVHUB_ALSO (files it does not track, local/ among them, ship with it)", tracked.join(" "))
}

/// Which of `files` the pin's commits hold: a run at the pin alone (`--rev`) refuses them in
/// `DEVHUB_ALSO` ([`also_with_rev`]), and ships the rest beside its commits.
pub fn tracked_at_pin(root: &Path, pin: &super::Pin, files: &[String]) -> Result<Vec<String>, String> {
    let blobs = pin_blobs(root, pin, files)?;
    Ok(files.iter().filter(|p| blobs.get(*p).is_some_and(|b| b != "new")).cloned().collect())
}

/// What never ships even when a run names it (`DEVHUB_ALSO`): `local/` does then (a lane's
/// bench scripts), build output, agent state and atomic writes' temp files never.
pub fn never_ships_named(path: &str) -> bool {
    path.split('/').any(|c| matches!(c, ".claude" | "target" | "__pycache__")) || path.rsplit('/').next().is_some_and(atomic_temp)
}

/// The temp file of an atomic write, `<name>.tmp.<pid>.<hex>`, renamed onto `<name>` once written:
/// the final file ships, never it. A live session shipped `support.rs.tmp.81511.<hex>` after its
/// rename, and the edit failed on its box (W3766, 11-06).
fn atomic_temp(name: &str) -> bool {
    let Some((base, tail)) = name.rsplit_once(".tmp.") else { return false };
    let Some((pid, hex)) = tail.split_once('.') else { return false };
    !base.is_empty() && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) && !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The repo's main checkout rather than a linked worktree (a lane's): the work uncommitted there is
/// a person's, and goes to a box only when asked for by name.
pub fn is_main_checkout(root: &Path) -> bool {
    root.join(".git").is_dir()
}

/// Raw bytes per `ship-put` (base64 makes a frame of ~350 KB: under the link's 1 MB frames).
pub const CHUNK: usize = 256 << 10;
/// Manifest entries per `ship-have`.
const HAVE_BATCH: usize = 1500;
/// Requests in flight per channel.
const WINDOW: usize = 64;

/// One file of the manifest.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub mtime_us: u64,
    pub exec: bool,
    /// a symlink's target (shipped as a link, not its content)
    pub link: Option<String>,
}

/// A regular file's contribution to [`source_id`]. Only executable files need
/// a tag, so ordinary files retain their existing content IDs.
pub fn source_hash(hash: String, executable: bool) -> String {
    if executable { format!("x:{hash}") } else { hash }
}

/// Which source a run took on top of its commits: the pin, each shipped path's [`source_hash`]
/// (a link's target hash for links) and the deleted paths. The same files at one pin say the
/// same, whichever lease ships them and however the list is ordered.
pub fn source_id(pin: &str, files: &[(String, String)], deleted: &[String]) -> String {
    let mut files: Vec<&(String, String)> = files.iter().collect();
    files.sort();
    let mut deleted: Vec<&String> = deleted.iter().collect();
    deleted.sort();
    let mut text = format!("{pin}\n");
    for (path, hash) in files { text.push_str(&format!("f\t{path}\t{hash}\n")); }
    for path in deleted { text.push_str(&format!("d\t{path}\n")); }
    makepad_network::digest::sha256_hash(text.as_bytes())[..8].iter().map(|b| format!("{b:02x}")).collect()
}

pub fn blob_hash(bytes: &[u8]) -> String {
    makepad_network::digest::sha256_hash(bytes).iter().map(|x| format!("{x:02x}")).collect()
}

/// [`source_id`] of the files as they are under `dir` (one it cannot read says so in the id).
pub fn source_in(dir: &Path, pin: &str, shipped: &[String], deleted: &[String]) -> String {
    source_from_stage(dir, dir, pin, shipped, deleted)
}

/// Hash the actual published bytes. On platforms without Unix modes, the
/// received execute bit is recorded against the staging path by `put`.
pub(super) fn source_from_stage(dir: &Path, _staged: &Path, pin: &str, shipped: &[String], deleted: &[String]) -> String {
    let hash = |p: &String| {
        let file = dir.join(p);
        if let Ok(target) = std::fs::read_link(&file) {
            return blob_hash(target.to_string_lossy().as_bytes());
        }
        let Ok((bytes, _, meta)) = read_stable(&file) else { return "unread".to_string() };
        let exec = is_exec(&meta);
        #[cfg(not(unix))]
        let exec = WROTE.lock().unwrap().as_ref().and_then(|w| w.get(_staged)).and_then(|m| m.get(p)).map_or(exec, |r| r.2);
        source_hash(blob_hash(&bytes), exec)
    };
    source_id(pin, &shipped.iter().map(|p| (p.clone(), hash(p))).collect::<Vec<_>>(), deleted)
}

fn b64(b: &[u8]) -> String {
    makepad_network::digest::base64_encode(b)
}

fn unb64(s: &str) -> Option<Vec<u8>> {
    super::exec::b64_decode(s)
}

/// What the node wrote per work dir: path -> (source size, source mtime µs, source x, the
/// written file's size and mtime µs). Memory only: a restarted hub ships each file once more.
type Wrote = std::collections::HashMap<PathBuf, std::collections::HashMap<String, (u64, u64, bool, u64, u64)>>;
static WROTE: std::sync::Mutex<Option<Wrote>> = std::sync::Mutex::new(None);

fn mtime_us(m: &std::fs::Metadata) -> u64 {
    m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_micros() as u64)
}

/// Mirror the permission Git records in a regular blob's tree entry.
pub(super) fn mode_executable(mode: u32) -> bool { mode & 0o100 != 0 }

#[cfg(unix)]
pub(super) fn is_exec(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    mode_executable(m.permissions().mode())
}

#[cfg(not(unix))]
fn is_exec(_m: &std::fs::Metadata) -> bool {
    false
}

/// The manifest entry of `rel` under `root` (a dir expands to its files); symlinks are not followed.
pub fn entries(root: &Path, rel: &str, out: &mut Vec<Entry>) -> Result<(), String> {
    let p = root.join(rel);
    let m = std::fs::symlink_metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    if m.file_type().is_symlink() {
        let t = std::fs::read_link(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        out.push(Entry { path: rel.to_string(), size: 0, mtime_us: 0, exec: false, link: Some(t.to_string_lossy().into_owned()) });
    } else if m.is_dir() {
        let mut kids: Vec<String> = std::fs::read_dir(&p).map_err(|e| format!("{}: {e}", p.display()))?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        kids.sort();
        for k in kids {
            entries(root, &format!("{}/{k}", rel.trim_end_matches('/')), out)?;
        }
    } else if m.is_file() {
        out.push(Entry { path: rel.to_string(), size: m.len(), mtime_us: mtime_us(&m), exec: is_exec(&m), link: None });
    }
    Ok(())
}

fn manifest_line(e: &Entry) -> String {
    match &e.link {
        Some(t) => format!("{}\tL\t{}", e.path, t),
        None => format!("{}\t{}\t{}\t{}", e.path, e.size, e.mtime_us, e.exec as u8),
    }
}

// ---- the node side (the lease executor calls these with the lease's work dir)

/// A relative path that stays inside its root.
pub(crate) fn inside(rel: &str) -> bool {
    let p = Path::new(rel);
    !rel.is_empty() && !p.is_absolute() && !rel.contains(['\\', '\0', '\t', '\n', '\r']) && rel.split('/').all(|c| !matches!(c, "" | "." | "..")) && p.components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Per-lease transfer state. Only complete packs go to the sink. File bytes go
/// directly to its staging area, with the manifest state discarded at publication.
#[derive(Default)]
pub(super) struct EmbeddedShip {
    packs: BTreeMap<String, (u64, Vec<u8>)>,
    files: BTreeMap<String, (u64, u64, bool)>,
    closed: bool,
}

impl EmbeddedShip {
    pub fn close(&mut self, sink: &dyn super::runner::LeaseSourceSink, id: &str) {
        self.closed = true;
        sink.lease_end(id);
    }

    pub fn receive(&mut self, sink: &dyn super::runner::LeaseSourceSink, id: &str, pin: &super::Pin, word: &str, rest: &str) -> Result<String, String> {
        if self.closed { return Err(format!("lease {id} ended")); }
        match word {
            "git-have" | "git-pack-put" => {
                let (repo, args) = rest.split_once(' ').ok_or("missing git repository or arguments")?;
                if repo != "makepad" && !pin.nested.contains_key(repo) { return Err(format!("unrequested repository {repo}")); }
                if word == "git-have" {
                    let oids = args.trim().split(',').map(|s| ObjectId::from_hex(s).map(|oid| *oid.as_bytes()).map_err(|e| e.to_string())).collect::<Result<Vec<_>, _>>()?;
                    let missing = sink.git_have(id, repo, &oids)?;
                    let names = missing.into_iter().map(|oid| format!("\"{}\"", ObjectId::from_bytes(oid))).collect::<Vec<_>>();
                    return Ok(format!("{{\"missing\":[{}]}}", names.join(",")));
                }
                let mut args = args.split_whitespace();
                let off = args.next().and_then(|s| s.parse::<u64>().ok()).ok_or("git-pack-put: bad offset")?;
                let size = args.next().and_then(|s| s.parse::<u64>().ok()).ok_or("git-pack-put: bad size")?;
                let data = args.next().and_then(unb64).ok_or("git-pack-put: expected base64 chunk")?;
                if args.next().is_some() || data.is_empty() || off > size || data.len() as u64 > size - off {
                    return Err("git-pack-put: invalid chunk".into());
                }
                if off == 0 { self.packs.insert(repo.into(), (size, Vec::new())); }
                let (expected, bytes) = self.packs.get_mut(repo).ok_or("git-pack-put: missing start")?;
                if size != *expected || off != bytes.len() as u64 { return Err("git-pack-put: discontinuous pack".into()); }
                bytes.extend_from_slice(&data);
                if bytes.len() as u64 == size {
                    let (_, pack) = self.packs.remove(repo).unwrap();
                    sink.git_put_pack(id, repo, &pack)?;
                }
            }
            "ship-have" => {
                let raw = unb64(rest.trim()).ok_or("ship-have: manifest is not base64")?;
                let mut need = Vec::new();
                for (i, line) in std::str::from_utf8(&raw).map_err(|_| "ship-have: invalid manifest")?.lines().enumerate() {
                    let mut fields = line.split('\t');
                    let path = fields.next().filter(|p| inside(p)).ok_or("ship-have: bad path")?;
                    let size = fields.next().and_then(|v| v.parse::<u64>().ok()).ok_or("ship-have: expected regular file")?;
                    let mtime = fields.next().and_then(|v| v.parse::<u64>().ok()).ok_or("ship-have: bad mtime")?;
                    let exec = fields.next() == Some("1");
                    if self.files.get(path) != Some(&(size, mtime, exec)) { need.push(i.to_string()); }
                }
                return Ok(format!("{{\"need\":[{}]}}", need.join(",")));
            }
            "ship-put" => {
                let Chunk { rel, off, size, mtime, exec, data } = decode_put(rest)?;
                self.files.remove(&rel);
                sink.ship_blob(id, &rel, off, &data, size, exec)?;
                if off + data.len() as u64 == size { self.files.insert(rel, (size, mtime, exec)); }
            }
            _ => return Err(format!("{word} unsupported for embedded sources")),
        }
        Ok("{}".into())
    }

    pub fn commit(&mut self, sink: &dyn super::runner::LeaseSourceSink, id: &str, pin: &super::Pin, shipped: &[String], deleted: &[String], live: bool) -> Result<String, String> {
        if self.closed { return Err(format!("lease {id} ended")); }
        if !self.packs.is_empty() { return Err("ship-done: incomplete pack".into()); }
        let mut paths = BTreeSet::new();
        if shipped.iter().chain(deleted).any(|p| !inside(p) || !paths.insert(p)) {
            return Err("ship-done: invalid or conflicting path".into());
        }
        let source = sink.ship_commit(id, pin, shipped, deleted, live)?;
        self.files.clear();
        Ok(source)
    }
}

/// Clear cached staging paths whose file/directory shape changed since the previous save.
pub fn stage(work: &Path, manifest_b64: &str) -> Result<(), String> {
    let raw = unb64(manifest_b64).ok_or("ship-have: manifest is not base64")?;
    for line in String::from_utf8_lossy(&raw).lines() {
        let rel = line.split('\t').next().filter(|p| inside(p)).ok_or("ship-have: bad path")?;
        let mut path = work.to_path_buf();
        let mut parts = Path::new(rel).components().peekable();
        while let Some(part) = parts.next() {
            path.push(part.as_os_str());
            match std::fs::symlink_metadata(&path) {
                Ok(m) if parts.peek().is_some() && !m.is_dir() => std::fs::remove_file(&path).map_err(|e| e.to_string())?,
                Ok(m) if parts.peek().is_none() && m.is_dir() => std::fs::remove_dir_all(&path).map_err(|e| e.to_string())?,
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
                _ => {}
            }
        }
    }
    Ok(())
}

/// `ship-have <b64 manifest>` (after the lease id): the indexes of the entries this work dir
/// lacks or holds differently.
pub fn have(work: &Path, manifest_b64: &str) -> Result<String, String> {
    let raw = unb64(manifest_b64).ok_or("ship-have: manifest is not base64")?;
    let text = String::from_utf8_lossy(&raw);
    let mut need = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let f: Vec<&str> = line.split('\t').collect();
        let Some(path) = f.first().filter(|p| inside(p)) else { return Err(format!("ship-have: bad path in entry {i}")) };
        let p = work.join(path);
        let held = match f.get(1) {
            Some(&"L") => std::fs::read_link(&p).is_ok_and(|t| Some(t.to_string_lossy().as_ref()) == f.get(2).copied()),
            _ => {
                let (size, mtime, x) = (f.get(1).and_then(|v| v.parse::<u64>().ok()), f.get(2).and_then(|v| v.parse::<u64>().ok()), f.get(3) == Some(&"1"));
                // held: this node wrote it from a source of that size, mtime and mode, and it is
                // still the file it wrote (a checkout, a restore or an edit since makes it a miss)
                let rec = WROTE.lock().unwrap().as_ref().and_then(|w| w.get(work)).and_then(|m| m.get(*path)).copied();
                rec.is_some_and(|(ss, sm, sx, ws, wm)| Some(ss) == size && Some(sm) == mtime && sx == x && std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.len() == ws && mtime_us(&m) == wm && (cfg!(not(unix)) || is_exec(&m) == x)))
            }
        };
        if !held {
            need.push(i.to_string());
        }
    }
    Ok(format!("{{\"need\":[{}]}}", need.join(",")))
}

struct Chunk {
    rel: String,
    off: u64,
    size: u64,
    mtime: u64,
    exec: bool,
    data: Vec<u8>,
}

fn decode_put(rest: &str) -> Result<Chunk, String> {
    let mut w: Vec<&str> = rest.splitn(6, ' ').collect();
    // an empty file's data is empty (the line's trailing space is trimmed off)
    if w.len() == 5 {
        w.push("");
    }
    let [off, size, mtime, x, path, data] = w[..] else { return Err("usage: ship-put <id> <off> <size> <mtime_us> <x> <path b64> <data b64>".into()) };
    let (Ok(off), Ok(size), Ok(mtime)) = (off.parse::<u64>(), size.parse::<u64>(), mtime.parse::<u64>()) else { return Err("ship-put: bad numbers".into()) };
    let rel = unb64(path).and_then(|b| String::from_utf8(b).ok()).filter(|r| inside(r)).ok_or("ship-put: bad path")?;
    let data = unb64(data.trim()).ok_or("ship-put: data is not base64")?;
    if off > size || data.len() as u64 > size - off {
        return Err(format!("ship-put {rel}: past its size"));
    }
    Ok(Chunk { rel, off, size, mtime, exec: x == "1", data })
}

/// `ship-put <off> <size> <mtime µs> <x> <path b64> <data b64>` (after the lease id): one chunk.
pub fn put(work: &Path, rest: &str) -> Result<String, String> {
    let Chunk { rel, off, size, mtime, exec, data } = decode_put(rest)?;
    let dst = work.join(&rel);
    let part = PathBuf::from(format!("{}.devhub-part", dst.display()));
    if let Some(d) = dst.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let open = || std::fs::OpenOptions::new().write(true).create(true).truncate(off == 0).open(&part);
    // a prune of the same lane dir (another ship's) may remove the dir that just emptied: make it again
    let mut f = match open() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(d) = dst.parent() {
                std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
            }
            open().map_err(|e| format!("{}: {e}", part.display()))?
        }
        r => r.map_err(|e| format!("{}: {e}", part.display()))?,
    };
    f.seek(SeekFrom::Start(off)).and_then(|_| f.write_all(&data)).map_err(|e| format!("{}: {e}", part.display()))?;
    if off + data.len() as u64 == size {
        // the node's own time stays the mtime (never the source's)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }))
                .map_err(|e| format!("{}: {e}", part.display()))?;
        }
        drop(f);
        if std::fs::symlink_metadata(&dst).is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_file(&part);
            return Err(format!("ship-put {rel}: a directory is in the way"));
        }
        std::fs::rename(&part, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        if let Ok(m) = std::fs::symlink_metadata(&dst) {
            WROTE.lock().unwrap().get_or_insert_with(Default::default).entry(work.to_path_buf()).or_default().insert(rel, (size, mtime, exec, m.len(), mtime_us(&m)));
        }
        return Ok("{\"done\":1}".into());
    }
    Ok(format!("{{\"off\":{}}}", off + data.len() as u64))
}

/// `ship-link <path b64> <target b64>` (after the lease id): a symlink (Unix nodes; Windows
/// skips it: creating one needs a privilege a node does not have).
pub fn link(work: &Path, rest: &str) -> Result<String, String> {
    let (path, target) = rest.split_once(' ').ok_or("usage: ship-link <id> <path b64> <target b64>")?;
    let rel = unb64(path).map(|b| String::from_utf8_lossy(&b).into_owned()).filter(|r| inside(r)).ok_or("ship-link: bad path")?;
    let target = unb64(target.trim()).map(|b| String::from_utf8_lossy(&b).into_owned()).ok_or("ship-link: bad target")?;
    make_link(&work.join(rel), &target)
}

#[cfg(unix)]
fn make_link(dst: &Path, target: &str) -> Result<String, String> {
    if let Some(d) = dst.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let _ = std::fs::remove_file(dst);
    std::os::unix::fs::symlink(target, dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    Ok("{\"done\":1}".into())
}

#[cfg(not(unix))]
fn make_link(_dst: &Path, _target: &str) -> Result<String, String> {
    Ok("{\"skipped\":\"symlink\"}".into())
}

// ---- job inputs: archives a run reads (a test corpus), kept per box by their hash

/// `--input NAME=<path>`: a folder or a file on the client; the run finds the folder's entries, or
/// the file under its own name, in the folder `$NAME`. It travels as an LZ4 tree bundle
/// ([`makepad_tree_bundle`]) packed for the ship; a bundle or a tar archive made before
/// ([`is_tar`]) goes as it is and is unpacked. It goes to a box by its content's hash, once: the box
/// keeps it in `<work>/inputs/<hash>` for the next lease that names it, a cache the disk guard
/// reclaims when no lease uses it. The rustc tests/ui corpus was a folder on one node only, so
/// every ui job waited for that node while others were free (11-07).
#[derive(Clone, Debug, PartialEq)]
pub struct Input {
    pub name: String,
    pub path: PathBuf,
}

impl Input {
    pub fn parse(spec: &str) -> Result<Input, String> {
        let (name, path) = spec.split_once('=').ok_or("--input is NAME=<folder or file>")?;
        let env_name = !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !env_name { return Err(format!("--input {name}=..: NAME is the run's environment variable (letters, digits and _)")); }
        let path = PathBuf::from(path);
        if !path.is_dir() && !path.is_file() { return Err(format!("--input {name}: {} is not a folder or a file", path.display())); }
        Ok(Input { name: name.to_string(), path })
    }
}

/// Whether the file at `path` is a tar archive, by its first bytes: tar's own magic, or a compressed
/// file's unless its name says that something else is in it (`log.json.gz`).
fn is_tar(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path)?.take(512).read_to_end(&mut head)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    let packed = [&b"\x1f\x8b"[..], b"BZh", b"\xfd7zXZ\0", b"\x28\xb5\x2f\xfd"].iter().any(|magic| head.starts_with(magic));
    let other = [".gz", ".bz2", ".xz", ".zst"].iter().any(|ext| name.strip_suffix(ext).is_some_and(|stem| !stem.ends_with(".tar")));
    Ok(name.ends_with(".tar") || head.get(257..262) == Some(b"ustar") || (packed && !other))
}

/// A path of this process's own in the temp folder, whose file or folder goes with it.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Scratch(std::env::temp_dir().join(format!("devhub-input-{}-{n}", std::process::id())))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0).or_else(|_| std::fs::remove_dir_all(&self.0));
    }
}

/// An input as it travels: one file, named by its hash.
struct Parcel {
    file: PathBuf,
    hash: String,
    /// a tree bundle, not a tar archive
    bundle: bool,
    /// its file where the parcel was made for the ship
    _made: Option<Scratch>,
}

impl Parcel {
    fn of(path: &Path) -> Result<Parcel, String> {
        let io = |e: std::io::Error| format!("{}: {e}", path.display());
        if path.is_file() {
            let bundle = makepad_tree_bundle::is_bundle(path).map_err(io)?;
            if bundle || is_tar(path).map_err(io)? {
                return Ok(Parcel { file: path.to_path_buf(), hash: input_hash(path)?, bundle, _made: None });
            }
        }
        let made = Scratch::new();
        let out = std::fs::File::create_new(&made.0).map_err(|e| format!("{}: {e}", made.0.display()))?;
        makepad_tree_bundle::pack(path, out).map_err(|e| format!("packing {e}"))?;
        Ok(Parcel { file: made.0.clone(), hash: input_hash(&made.0)?, bundle: true, _made: Some(made) })
    }

    /// The same tree as a tar archive, for a box that takes no bundles ([`Held::bundles`]).
    fn as_tar(&self) -> Result<Parcel, String> {
        let (tree, made) = (Scratch::new(), Scratch::new());
        std::fs::File::open(&self.file).and_then(|f| makepad_tree_bundle::unpack(f, &tree.0)).map_err(|e| format!("{}: {e}", self.file.display()))?;
        let out = std::process::Command::new(crate::os::tool("tar")).env("COPYFILE_DISABLE", "1")
            .arg("-cf").arg(&made.0).arg("-C").arg(&tree.0).arg(".").output().map_err(|e| format!("tar: {e}"))?;
        if !out.status.success() {
            return Err(format!("`tar -cf` for an older hub failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(Parcel { file: made.0.clone(), hash: input_hash(&made.0)?, bundle: false, _made: Some(made) })
    }
}

/// A box's answer to `input-have`.
#[derive(Default)]
struct Held {
    /// the input's folder there, when the box holds it
    dir: Option<String>,
    /// it unpacks tree bundles. A hub from before them says nothing, and a Linux VM's lease never
    /// does: the agent-init of its image unpacks its inputs, and an image is updated apart from the hub.
    bundles: bool,
}

/// What goes to a box for the input at `path`, and where the box holds it already.
fn parcel_for(path: &Path, have: &mut dyn FnMut(&str) -> Result<Held, String>) -> Result<(Parcel, Option<String>), String> {
    let parcel = Parcel::of(path)?;
    let held = have(&parcel.hash)?;
    if held.dir.is_some() || held.bundles || !parcel.bundle { return Ok((parcel, held.dir)); }
    let tar = parcel.as_tar()?;
    let held = have(&tar.hash)?;
    Ok((tar, held.dir))
}

/// The name an input goes by: the sha256 of its bundle or archive, in hex.
pub fn input_hash(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = makepad_network::digest::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Ok(h.finalise().iter().map(|b| format!("{b:02x}")).collect())
}

pub(crate) use makepad_agent_vm_proto::is_input_hash as is_hash;

/// Where a box keeps input `hash`, unpacked.
pub fn input_dir(work: &Path, hash: &str) -> PathBuf {
    work.join("inputs").join(hash)
}

/// `input-have <id> <hash>`: the input's folder when the box holds it.
pub fn input_have(work: &Path, hash: &str) -> Result<Option<PathBuf>, String> {
    if !is_hash(hash) { return Err(format!("input-have: bad hash `{hash}`")); }
    let dir = input_dir(work, hash);
    Ok(dir.is_dir().then_some(dir))
}

/// `input-put <id> <hash> <off> <size> <data b64>`: a chunk of the archive into the lease's `tmp`.
/// After its last byte the archive is checked against its hash, unpacked beside it and moved
/// into the box's inputs whole (two leases shipping it at once: the first move wins). The
/// input's folder once it is in place.
pub fn input_put(work: &Path, tmp: &Path, rest: &str) -> Result<Option<PathBuf>, String> {
    receive_input(tmp, rest, |hash, part| place_input(work, tmp, hash, part))
}

// The MakepadOS worker cannot spawn a host tar process. Publish one
// immutable archive per hash in this lease, outside its writable subtree.
pub(super) fn vm_input(tmp: &Path, word: &str, hash: &str, rest: &str) -> Result<Option<PathBuf>, String> {
    use makepad_agent_vm_proto::{BUILD_ARCHIVES, BUILD_HOMES, BUILD_INPUTS};
    if !is_hash(hash) { return Err("invalid VM input hash".into()); }
    let dir = tmp.join(BUILD_ARCHIVES);
    let input = dir.join(hash);
    let guest = Path::new(if word == "input-home" { BUILD_HOMES } else { BUILD_INPUTS }).join(hash);
    match word {
        "input-have" => Ok(input.is_file().then_some(guest)),
        "input-home" => input.is_file().then_some(Some(guest)).ok_or_else(|| format!("input-home: missing VM input {hash}")),
        "input-put" => receive_input(tmp, rest, |received, part| {
            if hash != received { return Err("changed VM input hash".into()); }
            std::fs::create_dir_all(&dir).and_then(|_| std::fs::rename(part, &input))
                .map_err(|e| format!("stage VM input {hash}: {e}"))?;
            Ok(guest)
        }),
        _ => Err("unknown input operation".into()),
    }
}

fn receive_input(tmp: &Path, rest: &str,
    place: impl FnOnce(&str, &Path) -> Result<PathBuf, String>) -> Result<Option<PathBuf>, String> {
    let mut w: Vec<&str> = rest.splitn(4, ' ').collect();
    if w.len() == 3 {
        w.push("");
    }
    let [hash, off, size, data] = w[..] else { return Err("usage: input-put <id> <hash> <off> <size> <data b64>".into()) };
    if !is_hash(hash) { return Err(format!("input-put: bad hash `{hash}`")); }
    let (Ok(off), Ok(size)) = (off.parse::<u64>(), size.parse::<u64>()) else { return Err("input-put: bad numbers".into()) };
    let data = unb64(data.trim()).ok_or("input-put: data is not base64")?;
    let end = off.checked_add(data.len() as u64).filter(|n| *n <= size)
        .ok_or_else(|| format!("input-put {hash}: past its size"))?;
    std::fs::create_dir_all(tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let part = tmp.join(format!("input-{hash}.part"));
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(off == 0).open(&part).map_err(|e| format!("{}: {e}", part.display()))?;
    f.seek(SeekFrom::Start(off)).and_then(|_| f.write_all(&data)).map_err(|e| format!("{}: {e}", part.display()))?;
    drop(f);
    if end < size { return Ok(None); }
    let placed = (|| {
        let len = std::fs::metadata(&part).map_err(|e| format!("{}: {e}", part.display()))?.len();
        let got = input_hash(&part)?;
        if len != size || got != hash {
            return Err(format!("input {hash}: its {len} bytes hash to {got}: the archive changed while it shipped"));
        }
        place(hash, &part)
    })();
    let _ = std::fs::remove_file(&part);
    placed.map(Some)
}

/// Where a lease's app keeps its per-user state when it was given a home of its own
/// ([`input_home`]): in its `tmp`, so it goes with the lease.
pub fn app_home(tmp: &Path) -> PathBuf {
    tmp.join("app-home")
}

/// `input-home <id> <hash>`: the lease's own app home ([`app_home`]), made afresh as a copy of
/// input `hash` the box holds. The app writes there (its settings, autosave, what it imports),
/// never into the inputs every lease of the box shares.
pub fn input_home(work: &Path, tmp: &Path, hash: &str) -> Result<PathBuf, String> {
    let from = input_have(work, hash)?.ok_or_else(|| format!("input-home: the box holds no input {hash}"))?;
    let home = app_home(tmp);
    let _ = std::fs::remove_dir_all(&home);
    copy_tree(&from, &home)?;
    Ok(home)
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for e in std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let e = e.map_err(|e| format!("{}: {e}", from.display()))?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let kind = e.file_type().map_err(|e| format!("{}: {e}", src.display()))?;
        if kind.is_dir() {
            copy_tree(&src, &dst)?;
        } else if kind.is_symlink() {
            #[cfg(unix)]
            std::fs::read_link(&src).and_then(|t| std::os::unix::fs::symlink(t, &dst)).map_err(|e| format!("{}: {e}", src.display()))?;
        } else {
            std::fs::copy(&src, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        }
    }
    Ok(())
}

fn place_input(work: &Path, tmp: &Path, hash: &str, part: &Path) -> Result<PathBuf, String> {
    let unpack = tmp.join(format!("input-{hash}"));
    let _ = std::fs::remove_dir_all(&unpack);
    std::fs::create_dir_all(&unpack).map_err(|e| format!("{}: {e}", unpack.display()))?;
    if let Err(e) = unpack_archive(part, &unpack) {
        let _ = std::fs::remove_dir_all(&unpack);
        return Err(format!("input {hash}: {e}"));
    }
    let dir = input_dir(work, hash);
    if let Some(d) = dir.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    match std::fs::rename(&unpack, &dir) {
        Ok(()) => Ok(dir),
        // another lease's ship of it moved first
        Err(_) if dir.is_dir() => {
            let _ = std::fs::remove_dir_all(&unpack);
            Ok(dir)
        }
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

fn unpack_archive(part: &Path, unpack: &Path) -> Result<(), String> {
    if !makepad_tree_bundle::is_bundle(part).map_err(|e| format!("{}: {e}", part.display()))? { return unpack_tar(part, unpack); }
    std::fs::File::open(part).and_then(|f| makepad_tree_bundle::unpack(f, unpack)).map_err(|e| format!("unpacking its bundle: {e}"))
}

#[cfg(feature = "embedded-archives")]
fn unpack_tar(part: &Path, unpack: &Path) -> Result<(), String> {
    std::fs::File::open(part).and_then(|f| relax_base::tar::unpack_archive(f, unpack))
        .map_err(|e| format!("unpacking tar archive: {e}"))
}

/// The box's own `tar`: it reads every compression, and links and names relax_base's reader refuses.
#[cfg(not(feature = "embedded-archives"))]
fn unpack_tar(part: &Path, unpack: &Path) -> Result<(), String> {
    let out = std::process::Command::new(crate::os::tool("tar")).arg("-xf").arg(part).arg("-C").arg(unpack)
        .output().map_err(|e| format!("tar: {e}"))?;
    if out.status.success() { Ok(()) } else {
        Err(format!("`tar -xf` of it failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

// ---- the client side

/// Requests on one routed channel to a node service, up to [`WINDOW`] in flight; each answer is
/// its lines up to the `end` line.
pub(crate) struct Pipe {
    ch: makepad_remote::conn::Channel,
    pending: VecDeque<String>,
    buf: String,
    what: String,
    /// the node's own time on the answered requests (their `end` lines' ms)
    node_ms: u64,
}

impl Pipe {
    pub(crate) fn open(c: &Client, node: &str, service: &str) -> Result<Pipe, String> {
        let ch = c.open("route", &format!("{node} {service} ")).map_err(|e| format!("{node} {service}: {e}"))?;
        Ok(Pipe { ch, pending: VecDeque::new(), buf: String::new(), what: format!("{node} {service}"), node_ms: 0 })
    }

    /// Sends `line`; when the window is full, first takes the oldest answer (checked by `check`).
    pub(crate) fn send(&mut self, line: String, check: &mut dyn FnMut(&str, &[String]) -> Result<(), String>) -> Result<(), String> {
        if self.pending.len() >= WINDOW {
            self.take(check)?;
        }
        let tag = line.split(' ').nth(1).unwrap_or("").to_string();
        let mut l = line;
        l.push('\n');
        self.ch.send(l.into_bytes()).map_err(|e| format!("{}: {e}", self.what))?;
        self.pending.push_back(tag);
        Ok(())
    }

    fn take(&mut self, check: &mut dyn FnMut(&str, &[String]) -> Result<(), String>) -> Result<(), String> {
        let tag = self.pending.pop_front().unwrap_or_default();
        let mut lines = Vec::new();
        loop {
            while let Some(i) = self.buf.find('\n') {
                let l: String = self.buf.drain(..=i).collect();
                let l = l.trim();
                if l.is_empty() {
                    continue;
                }
                if l.starts_with("{\"end\":") {
                    self.node_ms += makepad_strict_json::parse(l.as_bytes()).ok().and_then(|v| v.get("ms").and_then(super::num)).map_or(0, |ms| ms as u64);
                    return check(&tag, &lines);
                }
                if let Some(e) = makepad_strict_json::parse(l.as_bytes()).ok().and_then(|v| v.get("err").and_then(|x| x.as_str()).map(str::to_string)) {
                    return Err(format!("{}: {e}", self.what));
                }
                lines.push(l.to_string());
            }
            match self.ch.recv() {
                Some(Event::Data(d)) => self.buf.push_str(&String::from_utf8_lossy(&d)),
                Some(Event::Opened(_)) => {}
                Some(Event::Closed(_, why)) => return Err(format!("{}: {why}", self.what)),
                None => return Err(format!("{}: the link ended", self.what)),
            }
        }
    }

    pub(crate) fn drain(&mut self, check: &mut dyn FnMut(&str, &[String]) -> Result<(), String>) -> Result<(), String> {
        while !self.pending.is_empty() {
            self.take(check)?;
        }
        Ok(())
    }
}

/// The in-process Git writer compresses complete objects against each other.
/// Append external REF_DELTA entries afterwards, preserving every OFS_DELTA
/// distance. The receiver builds the index after resolving those references.
#[derive(Default)]
struct GitPack {
    objects: Vec<PackInputObject>,
    deltas: Vec<u8>,
    refs: u32,
    bytes: usize,
}

impl GitPack {
    #[cfg(feature = "checkout")]
    fn ref_delta(&mut self, base: ObjectId, delta: &[u8]) {
        let mut size = delta.len();
        let mut byte = 0x70 | (size & 15) as u8; // type 7, low four size bits
        size >>= 4;
        while size != 0 {
            self.deltas.push(byte | 0x80);
            byte = (size & 127) as u8;
            size >>= 7;
        }
        self.deltas.push(byte);
        self.deltas.extend_from_slice(base.as_bytes());
        self.deltas.extend(relax_base::inflate::zlib_compress(delta, 6));
        self.refs += 1;
    }

    fn flush(&mut self, put: &mut impl FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
        if self.objects.is_empty() && self.refs == 0 { return Ok(()); }
        let built = makepad_git::build_pack_and_index(&self.objects, Default::default()).map_err(|e| e.to_string())?;
        let mut pack = built.pack;
        if self.refs > 0 {
            pack[8..12].copy_from_slice(&(built.object_count + self.refs).to_be_bytes());
            pack.truncate(pack.len() - 20);
            pack.append(&mut self.deltas);
            let mut sha = makepad_git::Sha1::new();
            sha.update(&pack);
            pack.extend_from_slice(&sha.finalize());
        }
        *self = Self::default();
        put(&pack)
    }
}

/// Send the commit and its tree, omitting history, gitlinks (separate pins)
/// and any subtree the peer already holds. An available first parent supplies
/// optional delta bases by path. Never read arbitrary peer-provided OIDs.
pub(super) fn send_git_tree(
    tip: ObjectId,
    mut read: impl FnMut(&ObjectId) -> Result<makepad_git::Object, String>,
    mut missing: impl FnMut(&[ObjectId]) -> Result<Vec<ObjectId>, String>,
    mut put: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut pack = GitPack::default();
    let mut todo = vec![tip];
    let mut seen = BTreeSet::from([tip]);
    let mut bases = BTreeMap::new();
    while !todo.is_empty() {
        for batch in std::mem::take(&mut todo).chunks(HAVE_BATCH) {
            let wants: BTreeSet<_> = missing(batch)?.into_iter().collect();
            for oid in batch.iter().filter(|oid| wants.contains(*oid)) {
                let object = read(oid)?;
                // Bound the batch by decoded bytes, including external deltas.
                // A larger object travels in its own pack, still sent in chunks.
                if pack.bytes + object.data.len() > CHUNK * WINDOW / 2 { pack.flush(&mut put)?; }
                pack.bytes += object.data.len();
                let base = bases.remove(oid).and_then(|b| read(&b).ok().filter(|o| o.kind == object.kind).map(|o| (b, o)));
                match object.kind {
                    ObjectKind::Commit if *oid == tip => {
                        let commit = makepad_git::commit::parse_commit(&object.data).map_err(|e| e.to_string())?;
                        if seen.insert(commit.tree) { todo.push(commit.tree); }
                        // A shallow source or target may have no parent at all.
                        if let Some(parent) = commit.first_parent().filter(|_| cfg!(feature = "checkout")) {
                            if missing(&[parent])?.is_empty() {
                                if let Some(old) = read(&parent).ok().and_then(|o| makepad_git::commit::parse_commit(&o.data).ok()) {
                                    bases.insert(commit.tree, old.tree);
                                }
                            }
                        }
                    }
                    ObjectKind::Tree => {
                        let tree = makepad_git::tree::parse_tree(&object.data).map_err(|e| e.to_string())?;
                        let before: BTreeMap<_, _> = base.as_ref().and_then(|(_, o)| makepad_git::tree::parse_tree(&o.data).ok())
                            .into_iter().flat_map(|t| t.entries).filter(|e| !e.is_gitlink()).map(|e| (e.name, e.oid)).collect();
                        for entry in tree.entries.into_iter().filter(|e| !e.is_gitlink() && seen.insert(e.oid)) {
                            if let Some(b) = before.get(&entry.name) { bases.insert(entry.oid, *b); }
                            todo.push(entry.oid);
                        }
                    }
                    ObjectKind::Blob => {}
                    _ => return Err(format!("invalid source object {oid}")),
                }
                #[cfg(feature = "checkout")]
                if let Some((id, base)) = base {
                    if let Some(delta) = makepad_git::make_delta_bytes(&base.data, &object.data) {
                        pack.ref_delta(id, &delta);
                        continue;
                    }
                }
                pack.objects.push(PackInputObject { kind: object.kind, data: object.data, path_hint: None });
            }
        }
    }
    pack.flush(&mut put)
}

pub(super) fn put_pack(c: &Client, node: &str, id: &str, repo: &str, pack: &[u8]) -> Result<(), String> {
    let mut pipe = Pipe::open(c, node, "git-pack-put")?;
    let mut ok = |_: &str, _: &[String]| Ok(());
    for (i, chunk) in pack.chunks(CHUNK).enumerate() {
        pipe.send(format!("git-pack-put {id} {repo} {} {} {}", i * CHUNK, pack.len(), b64(chunk)), &mut ok)?;
    }
    pipe.drain(&mut ok)
}

/// What a ship moved.
#[derive(Debug, Default, PartialEq)]
pub struct Shipped {
    pub files: usize,
    pub sent: usize,
    pub bytes: u64,
    /// the node's time on the puts and links (the rest of the send is the way there and back)
    pub node_ms: u64,
}

/// Ships `entries` from `root` into lease `id`'s work dir on `node`. `placed`: the caller knows each
/// entry's path holds a file on the node and its content changed since (a live session's edit of
/// files it shipped before), so the node needs them all and no ship-have round trip asks which
/// (~10 ms of a live edit's save -> frame).
pub fn send(c: &Client, node: &str, id: &str, root: &Path, entries: &[Entry], placed: bool) -> Result<Shipped, String> {
    let need = if placed { (0..entries.len()).collect() } else { need(c, node, id, entries)? };
    let mut out = Shipped { files: entries.len(), ..Default::default() };
    let mut ok = |_: &str, _: &[String]| Ok(());
    let mut put = Pipe::open(c, node, "ship-put")?;
    let mut links = Vec::new();
    for &i in &need {
        let e = &entries[i];
        if let Some(t) = &e.link {
            links.push((e.path.clone(), t.clone()));
            continue;
        }
        let (bytes, mtime_us, meta) = read_stable(&root.join(&e.path)).map_err(|err| format!("{}: {err}", e.path))?;
        put_bytes(&mut put, id, &e.path, &bytes, mtime_us, is_exec(&meta), &mut ok)?;
        out.sent += 1;
        out.bytes += bytes.len() as u64;
    }
    put.drain(&mut ok)?;
    out.node_ms += put.node_ms;
    if !links.is_empty() {
        let mut lp = Pipe::open(c, node, "ship-link")?;
        for (p, t) in links {
            lp.send(format!("ship-link {id} {} {}", b64(p.as_bytes()), b64(t.as_bytes())), &mut ok)?;
            out.sent += 1;
        }
        lp.drain(&mut ok)?;
        out.node_ms += lp.node_ms;
    }
    Ok(out)
}

/// The indexes of `entries` the node's work dir lacks or holds differently (ship-have).
fn need(c: &Client, node: &str, id: &str, entries: &[Entry]) -> Result<Vec<usize>, String> {
    let mut have = Pipe::open(c, node, "ship-have").map_err(|e| format!("{e} (a node hub from before the link ship has no ship-have: update its devhub)"))?;
    let mut need: Vec<usize> = Vec::new();
    let mut base = 0usize;
    let mut bases: VecDeque<usize> = VecDeque::new();
    let take_need = |bases: &mut VecDeque<usize>, lines: &[String], need: &mut Vec<usize>| -> Result<(), String> {
        let b = bases.pop_front().unwrap_or(0);
        let v = lines.first().and_then(|l| makepad_strict_json::parse(l.as_bytes()).ok()).ok_or("ship-have: no answer")?;
        for x in v.get("need").and_then(|n| n.as_arr()).unwrap_or(&[]) {
            if let Some(i) = super::num(x) {
                need.push(b + i as usize);
            }
        }
        Ok(())
    };
    for batch in entries.chunks(HAVE_BATCH) {
        let text: Vec<String> = batch.iter().map(manifest_line).collect();
        bases.push_back(base);
        base += batch.len();
        let line = format!("ship-have {id} {}", b64(text.join("\n").as_bytes()));
        have.send(line, &mut |_, lines| take_need(&mut bases, lines, &mut need))?;
    }
    have.drain(&mut |_, lines| take_need(&mut bases, lines, &mut need))?;
    need.sort_unstable();
    Ok(need)
}

/// A file's bytes with the mtime they were written at. The manifest's stat is older than the read
/// when the file is saved while the tree ships: the new text under the old mtime looked unchanged
/// to the node's cargo (it compares mtimes) until the file was touched again. So the stat is taken
/// around the read, again until both agree; a file that keeps changing goes with the mtime from
/// before its read (older than its text: the next ship sends it again).
pub(crate) fn read_stable(path: &Path) -> std::io::Result<(Vec<u8>, u64, std::fs::Metadata)> {
    let mut tries = 0;
    loop {
        let before = std::fs::metadata(path)?;
        let bytes = std::fs::read(path)?;
        let after = std::fs::metadata(path)?;
        let (t0, t1) = (mtime_us(&before), mtime_us(&after));
        if (t0 == t1 && after.len() == bytes.len() as u64) || tries >= 4 {
            return Ok((bytes, if t0 == t1 { t1 } else { t0 }, after));
        }
        tries += 1;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Freeze a file and its manifest from one read, even if the earlier
/// directory listing saw another size, mtime or executable bit.
pub(crate) fn snapshot_file(src: &Path, dst: &Path) -> std::io::Result<(Vec<u8>, u64, bool)> {
    let (bytes, mtime, meta) = read_stable(src)?;
    let mut file = std::fs::File::create(dst)?;
    file.write_all(&bytes)?;
    file.set_modified(UNIX_EPOCH + std::time::Duration::from_micros(mtime))?;
    file.set_permissions(meta.permissions())?;
    Ok((bytes, mtime, is_exec(&meta)))
}

fn put_bytes(p: &mut Pipe, id: &str, path: &str, bytes: &[u8], mtime_us: u64, exec: bool, ok: &mut dyn FnMut(&str, &[String]) -> Result<(), String>) -> Result<(), String> {
    let pb = b64(path.as_bytes());
    let size = bytes.len();
    let mut off = 0usize;
    loop {
        let end = (off + CHUNK).min(size);
        p.send(format!("ship-put {id} {off} {size} {mtime_us} {} {pb} {}", exec as u8, b64(&bytes[off..end])), ok)?;
        off = end;
        if off >= size {
            return Ok(());
        }
    }
}

/// An input as its run finds it on the box.
#[derive(Debug, PartialEq)]
pub struct Placed {
    pub name: String,
    pub hash: String,
    /// its folder on the box
    pub dir: String,
    /// the bytes this ship sent (0: the box held it)
    pub sent: u64,
}

/// `input-have`'s answer for an input the box does not hold. `bundles`: it unpacks tree bundles.
pub(super) fn not_held(bundles: bool) -> String {
    format!("{{\"have\":false{}}}", if bundles { ",\"bundles\":true" } else { "" })
}

fn takes_bundles(answer: &str) -> bool {
    makepad_strict_json::parse(answer.as_bytes()).ok().and_then(|v| v.get("bundles").and_then(|b| b.as_bool())) == Some(true)
}

/// Ships each input lease `id`'s box does not hold yet ([`input_put`]): where each one is there.
pub fn send_inputs(c: &Client, node: &str, id: &str, inputs: &[Input]) -> Result<Vec<Placed>, String> {
    use std::io::Read;
    let path_of = |lines: &[String]| lines.first().and_then(|l| makepad_strict_json::parse(l.as_bytes()).ok()).and_then(|v| v.get("path").and_then(|p| p.as_str()).map(str::to_string));
    let mut out = Vec::new();
    let mut have = |hash: &str| {
        let mut held = Held::default();
        let mut look = |_: &str, lines: &[String]| {
            held = Held { dir: path_of(lines), bundles: lines.first().is_some_and(|l| takes_bundles(l)) };
            Ok(())
        };
        Pipe::open(c, node, "input-have").and_then(|mut have| {
            have.send(format!("input-have {id} {hash}"), &mut look)?;
            have.drain(&mut look)
        }).map_err(|e| if e.contains("unsupported service") { format!("{e} (its hub is from before job inputs: it takes them once it updates)") } else { e })?;
        Ok(held)
    };
    for i in inputs {
        let (parcel, held) = parcel_for(&i.path, &mut have)?;
        let (file, hash) = (&parcel.file, parcel.hash.clone());
        if let Some(dir) = held {
            out.push(Placed { name: i.name.clone(), hash, dir, sent: 0 });
            continue;
        }
        let mut f = std::fs::File::open(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let size = f.metadata().map_err(|e| format!("{}: {e}", file.display()))?.len();
        let mut put = Pipe::open(c, node, "input-put")?;
        let mut placed = None;
        let mut done = |_: &str, lines: &[String]| { if let Some(p) = path_of(lines) { placed = Some(p); } Ok(()) };
        let mut buf = vec![0u8; CHUNK];
        let mut off = 0u64;
        loop {
            let mut n = 0;
            while n < CHUNK {
                match f.read(&mut buf[n..]).map_err(|e| format!("{}: {e}", file.display()))? {
                    0 => break,
                    k => n += k,
                }
            }
            put.send(format!("input-put {id} {hash} {off} {size} {}", b64(&buf[..n])), &mut done)?;
            off += n as u64;
            if n == 0 || off >= size {
                break;
            }
        }
        put.drain(&mut done)?;
        let dir = placed.ok_or_else(|| format!("{node}: input {} ({}) is not in place after its last byte", i.name, &hash[..12]))?;
        out.push(Placed { name: i.name.clone(), hash, dir, sent: off });
    }
    Ok(out)
}

/// Gives lease `id` on `node` an app home of its own seeded with `seed` (a folder, or anything else
/// an [`Input`] takes): shipped as an input ([`send_inputs`]: once per box by its hash), then
/// copied afresh into the lease's [`app_home`]. Its path on the box.
pub fn send_home(c: &Client, node: &str, id: &str, seed: &Path) -> Result<String, String> {
    let placed = send_inputs(c, node, id, &[Input { name: "MAKEPAD_TEST_HOME".into(), path: seed.to_path_buf() }])?;
    let hash = &placed.first().ok_or("send_home: no input placed")?.hash;
    let mut home = None;
    let mut got = |_: &str, lines: &[String]| {
        home = lines.first().and_then(|l| makepad_strict_json::parse(l.as_bytes()).ok()).and_then(|v| v.get("path").and_then(|p| p.as_str()).map(str::to_string));
        Ok(())
    };
    let mut p = Pipe::open(c, node, "input-home").map_err(|e| if e.contains("unsupported service") { format!("{e} (its hub is from before app homes: it takes them once it updates)") } else { e })?;
    p.send(format!("input-home {id} {hash}"), &mut got)?;
    p.drain(&mut got)?;
    home.ok_or_else(|| format!("{node}: no app home from input {}", &hash[..12]))
}

/// `cmd` with the placed inputs in its environment, as a `lease-run` takes one (`env K=V cmd`).
pub fn with_inputs(cmd: &[String], placed: &[Placed]) -> Vec<String> {
    if placed.is_empty() {
        return cmd.to_vec();
    }
    let vars = placed.iter().map(|p| format!("{}={}", p.name, p.dir));
    let rest = if cmd.first().is_some_and(|c| c == "env") { &cmd[1..] } else { cmd };
    std::iter::once("env".to_string()).chain(vars).chain(rest.iter().cloned()).collect()
}

#[cfg(test)]
mod read_tests {
    use super::*;

    #[test]
    fn vm_inputs_commit_only_verified_archives_in_the_requesting_lease() {
        use makepad_agent_vm_proto::{BUILD_ARCHIVES, BUILD_INPUTS, BUILD_HOMES};
        let root = std::env::temp_dir().join(format!("devhub-vm-input-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let data = b"private fixture";
        std::fs::write(root.join("fixture"), data).unwrap();
        let hash = input_hash(&root.join("fixture")).unwrap();
        let tmp = root.join("first");
        let send = |off: u64, size: u64, bytes: &[u8]| vm_input(&tmp, "input-put", &hash,
            &format!("{hash} {off} {size} {}", b64(bytes)));
        let have = |path| vm_input(path, "input-have", &hash, &hash).unwrap();
        let home = || vm_input(&tmp, "input-home", &hash, &hash);
        let len = data.len() as u64;
        assert!(send(u64::MAX, u64::MAX, b"x").is_err());
        assert!(send(0, 3, b"bad").is_err());
        assert!(home().is_err());
        assert_eq!(have(&tmp), None);
        assert!(vm_input(&tmp, "input-have", "../bad", "").is_err());
        assert_eq!(send(0, len, &data[..4]).unwrap(), None);
        assert_eq!(have(&tmp), None);
        let guest = Path::new(BUILD_INPUTS).join(&hash);
        assert_eq!(send(4, len, &data[4..]).unwrap(), Some(guest.clone()));
        assert_eq!(have(&tmp), Some(guest));
        assert_eq!(home().unwrap(), Some(Path::new(BUILD_HOMES).join(&hash)));
        assert_eq!(have(&root.join("second")), None);
        assert!(send(0, 3, b"bad").is_err());
        assert_eq!(std::fs::read(tmp.join(BUILD_ARCHIVES).join(hash)).unwrap(), data);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A folder and a plain file travel as bundles, the same tree under the same name; a bundle or a
    /// tar archive made before goes as it is.
    #[test]
    fn an_input_travels_as_a_bundle_unless_it_is_an_archive_already() {
        let root = Scratch::new();
        let dir = |name: &str| root.0.join(name);
        std::fs::create_dir_all(dir("tree/sub")).unwrap();
        std::fs::write(dir("tree/sub/case"), b"text").unwrap();
        std::fs::write(dir("kernel"), b"image").unwrap();
        let unpacked = |p: &Parcel, to: &str| {
            std::fs::create_dir(dir(to)).unwrap();
            unpack_archive(&p.file, &dir(to)).unwrap();
        };
        let tree = Parcel::of(&dir("tree")).unwrap();
        let made = tree.file.clone();
        assert!(tree.bundle && made.is_file());
        unpacked(&tree, "a");
        assert_eq!(std::fs::read(dir("a/sub/case")).unwrap(), b"text", "its entries, no folder around them");
        assert_eq!(Parcel::of(&dir("tree")).unwrap().hash, tree.hash);
        std::fs::copy(&tree.file, dir("packed")).unwrap();
        let packed = Parcel::of(&dir("packed")).unwrap();
        assert_eq!((&packed.file, &packed.hash), (&dir("packed"), &tree.hash), "never packed again");
        drop((tree, packed));
        assert!(!made.exists() && dir("packed").is_file(), "only what the ship made goes with it");
        unpacked(&Parcel::of(&dir("kernel")).unwrap(), "b");
        assert_eq!(std::fs::read(dir("b/kernel")).unwrap(), b"image");
        let mut ustar = vec![0u8; 1024];
        ustar[257..262].copy_from_slice(b"ustar");
        for (name, data, tar) in [("x", &ustar[..], true), ("zeros.tar", &[0; 1024], true), ("x.tgz", b"\x1f\x8b", true), ("x.tar.xz", b"\xfd7zXZ\0", true),
            ("mktemp", b"\x1f\x8b", true), ("log.json.gz", b"\x1f\x8b", false), ("notes.tgz", b"text", false), ("empty", b"", false)] {
            std::fs::write(dir(name), data).unwrap();
            assert_eq!(is_tar(&dir(name)).unwrap(), tar, "{name}");
            assert_eq!(Parcel::of(&dir(name)).unwrap().bundle, !tar, "{name}");
        }
    }

    /// A hub from before bundles, or a VM's lease, gets the same tree as a tar archive.
    #[test]
    fn a_box_that_takes_no_bundles_gets_a_tar_archive() {
        let root = Scratch::new();
        std::fs::create_dir_all(root.0.join("tree/sub")).unwrap();
        std::fs::write(root.0.join("tree/sub/case"), b"text").unwrap();
        let tree = root.0.join("tree");
        let (old, new) = ("{\"have\":false}", not_held(true));
        assert_eq!(not_held(false), old);
        assert!(takes_bundles(&new) && !takes_bundles(old) && !takes_bundles("{\"have\":true,\"path\":\"/x\"}"));
        let asked = |answer: &str, path: &Path| {
            let mut asked = Vec::new();
            let (parcel, held) = parcel_for(path, &mut |hash| {
                asked.push(hash.to_string());
                Ok(Held { dir: None, bundles: takes_bundles(answer) })
            }).unwrap();
            assert_eq!((held, asked.last()), (None, Some(&parcel.hash)));
            (parcel, asked.len())
        };
        let (bundle, asks) = asked(&new, &tree);
        assert!(bundle.bundle && asks == 1);
        let (tar, asks) = asked(old, &tree);
        assert!(!tar.bundle && asks == 2 && !makepad_tree_bundle::is_bundle(&tar.file).unwrap() && is_tar(&tar.file).unwrap());
        std::fs::create_dir(root.0.join("out")).unwrap();
        unpack_archive(&tar.file, &root.0.join("out")).unwrap();
        assert_eq!(std::fs::read(root.0.join("out/sub/case")).unwrap(), b"text");
        std::fs::copy(&tar.file, root.0.join("given")).unwrap();
        assert_eq!(asked(old, &root.0.join("given")).1, 1, "a tar archive is one already");
        let (_, held) = parcel_for(&tree, &mut |_| Ok(Held { dir: Some("/held".into()), bundles: false })).unwrap();
        assert_eq!(held.as_deref(), Some("/held"));
    }

    /// A file saved after the manifest listed it ships with the mtime of the text that goes, not
    /// the manifest's older one (else the node's cargo keeps its old build of it).
    #[test]
    fn a_file_saved_while_shipping_goes_with_its_new_mtime() {
        let dir = std::env::temp_dir().join(format!("devhub-ship-read-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.rs");
        std::fs::write(&f, "fn a() {}").unwrap();
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000)).unwrap();
        let mut listed = Vec::new();
        entries(&dir, "a.rs", &mut listed).unwrap();
        // saved after the listing: new text, a later mtime
        std::fs::write(&f, "fn a() { 1; }").unwrap();
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(2_000_000)).unwrap();
        let (bytes, mtime, _) = read_stable(&f).unwrap();
        assert_eq!(bytes, b"fn a() { 1; }");
        assert_eq!(mtime, 2_000_000_000_000, "the text's own mtime");
        assert_ne!(mtime, listed[0].mtime_us, "not the listing's");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file rewritten in place with its size and its mtime second kept ships its new text at
    /// once: by its nanoseconds, and where git staged it in its index's second or later (there
    /// its whole stat can be kept), by its content. Status went by the size and the second, so
    /// such an edit stayed the committed text on the node (11-06).
    #[cfg(feature = "checkout")]
    #[test]
    fn an_in_place_edit_keeping_size_and_mtime_second_ships() {
        use std::io::Write;
        use std::time::Duration;
        let repo = std::env::temp_dir().join(format!("devhub-ship-racy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| crate::orch::git(&repo, &[&["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"][..], args].concat()).unwrap().trim().to_string();
        let write = |p: &str, text: &str, at: std::time::SystemTime| {
            let mut f = std::fs::File::create(repo.join(p)).unwrap();
            f.write_all(text.as_bytes()).unwrap();
            f.set_modified(at).unwrap();
        };
        let now = crate::proto::wall_ms() / 1000;
        let at = |secs: u64, ms: u64| UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_millis(ms);
        write("old.rs", "fn a() {}\n", at(now - 100, 100));
        write("racy.rs", "fn b() {}\n", at(now + 100, 100));
        git(&["init", "-q", "-b", "work"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        let pin = crate::lease::Pin::at(&git(&["rev-parse", "HEAD"]));
        assert_eq!(uncommitted(&repo, &pin).unwrap(), (vec![], vec![]), "racily clean files of their text are clean");
        write("old.rs", "fn x() {}\n", at(now - 100, 200));
        write("racy.rs", "fn y() {}\n", at(now + 100, 100));
        assert_eq!(uncommitted(&repo, &pin).unwrap().0, ["old.rs", "racy.rs"]);
        let _ = std::fs::remove_dir_all(&repo);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_id_tracks_executable_changes_without_changing_plain_files() {
        let dir = std::env::temp_dir().join(format!("devhub-ship-mode-{}", std::process::id()));
        let staged = dir.join("staged");
        let paths = ["run".to_string()];
        let hash = blob_hash(b"same");
        let plain = source_id("pin", &[("run".into(), hash.clone())], &[]);
        let executable = source_id("pin", &[("run".into(), source_hash(hash, true))], &[]);
        assert_ne!(plain, executable);
        for (exec, expected) in [(0, &plain), (1, &executable), (0, &plain)] {
            put(&staged, &format!("0 4 1 {exec} {} {}", b64(b"run"), b64(b"same"))).unwrap();
            assert_eq!(&source_in(&staged, "pin", &paths, &[]), expected);
            std::fs::copy(staged.join("run"), dir.join("run")).unwrap();
            assert_eq!(&source_from_stage(&dir, &staged, "pin", &paths, &[]), expected);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = dir.join("run");
            for (mode, expected) in [(0o755, &executable), (0o655, &plain), (0o700, &executable)] {
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
                let (data, _, exec) = snapshot_file(&file, &staged.join("run")).unwrap();
                assert_eq!(data, b"same");
                assert_eq!(exec, expected == &executable);
                assert_eq!(&source_in(&staged, "pin", &paths, &[]), expected);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "checkout")]
    #[test]
    fn a_held_parent_supplies_external_pack_deltas_by_path() {
        use makepad_git::{oid::hash_object, Object};
        let mut objects = BTreeMap::new();
        let mut put = |kind: ObjectKind, data: Vec<u8>| {
            let id = hash_object(kind.as_str(), &data);
            objects.insert(id, Object { kind, data });
            id
        };
        let mut text = b"some unchanged source lines\n".repeat(256);
        let before = put(ObjectKind::Blob, text.clone());
        text.extend_from_slice(b"one edit\n");
        let blob = put(ObjectKind::Blob, text);
        let tree = |oid: ObjectId| [b"100644 source.rs\0".as_slice(), oid.as_bytes()].concat();
        let old = put(ObjectKind::Tree, tree(before));
        let root = put(ObjectKind::Tree, tree(blob));
        let who = "Test <test@example.com> 0 +0000";
        let parent = put(ObjectKind::Commit, format!("tree {old}\nauthor {who}\ncommitter {who}\n\nbase\n").into_bytes());
        let tip = put(ObjectKind::Commit, format!("tree {root}\nparent {parent}\nauthor {who}\ncommitter {who}\n\nedit\n").into_bytes());
        let held = [parent, old, before];
        let mut sent = BTreeSet::new();
        send_git_tree(tip, |oid| Ok(objects[oid].clone()),
            |ids| Ok(ids.iter().copied().filter(|id| !held.contains(id)).collect()), |bytes| {
                let pack = makepad_git::verify_and_index_thin_pack(bytes, |id| {
                    assert!(held.contains(id));
                    Some((objects[id].kind, objects[id].data.clone()))
                }).unwrap();
                assert!(pack.is_thin && makepad_git::verify_and_index_thin_pack(bytes, |_| None).is_err());
                sent.extend(pack.objects.into_iter().map(|(oid, _)| oid));
                Ok(())
            }).unwrap();
        assert_eq!(sent, BTreeSet::from([tip, root, blob]));
    }

    #[test]
    fn an_atomic_writes_temp_file_never_ships() {
        assert!(never_ships("libs/demo/src/support.rs.tmp.81511.2d68cbffff10"));
        assert!(never_ships_named("src/lib.rs.tmp.7.ab"));
        assert!(never_ships("local/bench.sh") && never_ships("apps/commercial/local/a") && never_ships("apps/source-library/local"));
        for keep in ["src/a.tmp.rs", "src/tmp.1.ab", "src/a.rs.tmp.81511", "src/a.rs.tmp.x1.ab", "src/a.rs.tmp.1.xyz", "src/a.rs", "apps/source-library/src/local.rs", "apps/local.rs"] {
            assert!(!never_ships(keep), "{keep}");
        }
    }

    /// A command that names a file in the lane's `local/` is refused before it asks, unless
    /// `DEVHUB_ALSO` ships it: its box would not have it (L1864458, 11-26). Tracked paths, build
    /// output and paths that are not here are not refused.
    #[test]
    fn a_command_naming_a_local_file_that_does_not_ship_is_refused() {
        let base = std::env::temp_dir().join(format!("devhub-unshipped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for f in ["local/x.ps1", "local/dir/a.sh", "src/a.rs", "target/host/x", "apps/demo/local/y.sh"] {
            std::fs::create_dir_all(base.join(f).parent().unwrap()).unwrap();
            std::fs::write(base.join(f), b"").unwrap();
        }
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let named = |cwd: &str, cmd: &[&str], also: &[&str]| named_unshipped(&base, cwd, &argv(cmd), &argv(also));
        assert_eq!(named("", &["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "local\\x.ps1"], &[]).as_deref(), Some("local/x.ps1"), "a Windows path's script");
        assert_eq!(named("", &["sh", "-c", "cd src && bash ./local/dir/a.sh --x"], &[]).as_deref(), Some("local/dir/a.sh"), "a shell's -c text");
        assert_eq!(named("", &["tool", "--input=local/x.ps1"], &[]).as_deref(), Some("local/x.ps1"), "a flag's value");
        assert_eq!(named("apps/demo", &["bash", "local/y.sh"], &[]).as_deref(), Some("apps/demo/local/y.sh"), "relative to the run's cwd");
        let inside_tree = format!("{}/local/x.ps1", base.display());
        assert_eq!(named("apps/demo", &["bash", &inside_tree], &[]).as_deref(), Some("local/x.ps1"), "an absolute path into the tree");
        assert_eq!(named("", &["sh", "-c", "bash local/dir/a.sh"], &["local/dir/"]), None, "DEVHUB_ALSO ships its dir");
        assert_eq!(named("", &["bash", "local/x.ps1"], &["local/x.ps1"]), None, "DEVHUB_ALSO ships the file");
        assert_eq!(named("", &["cat", "src/a.rs", "target/host/x", "local/missing.sh", "local"], &[]), None, "tracked, build output, not here, a bare dir name");
        assert!(unshipped_refusal("local/x.ps1").contains("DEVHUB_ALSO=local/x.ps1"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn have_put_link_on_a_work_dir() {
        let base = std::env::temp_dir().join(format!("devhub-ship-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (src, work) = (base.join("src"), base.join("work"));
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(src.join("a/b/one.txt"), b"hello").unwrap();
        let big: Vec<u8> = (0..(CHUNK * 2 + 17)).map(|i| (i * 7) as u8).collect();
        std::fs::write(src.join("big.bin"), &big).unwrap();
        std::fs::write(src.join("empty"), b"").unwrap();
        let mut es = Vec::new();
        entries(&src, "a", &mut es).unwrap();
        entries(&src, "big.bin", &mut es).unwrap();
        entries(&src, "empty", &mut es).unwrap();
        assert_eq!(es.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["a/b/one.txt", "big.bin", "empty"]);
        let man = |es: &[Entry]| b64(es.iter().map(manifest_line).collect::<Vec<_>>().join("\n").as_bytes());
        assert_eq!(have(&work, &man(&es)).unwrap(), r#"{"need":[0,1,2]}"#);
        for e in &es {
            let bytes = std::fs::read(src.join(&e.path)).unwrap();
            let mut off = 0;
            loop {
                let end = (off + CHUNK).min(bytes.len());
                let r = put(&work, &format!("{off} {} {} {} {} {}", bytes.len(), e.mtime_us, e.exec as u8, b64(e.path.as_bytes()), b64(&bytes[off..end]))).unwrap();
                off = end;
                if off >= bytes.len() {
                    assert_eq!(r, r#"{"done":1}"#);
                    break;
                }
            }
        }
        assert_eq!(std::fs::read(work.join("big.bin")).unwrap(), big);
        assert_eq!(std::fs::read(work.join("a/b/one.txt")).unwrap(), b"hello");
        assert_eq!(have(&work, &man(&es)).unwrap(), r#"{"need":[]}"#, "a second ship sends nothing");
        // a changed file is a miss again
        std::fs::write(src.join("a/b/one.txt"), b"hello!").unwrap();
        let mut es2 = Vec::new();
        entries(&src, "a", &mut es2).unwrap();
        assert_eq!(have(&work, &man(&es2)).unwrap(), r#"{"need":[0]}"#);
        // paths stay inside the work dir
        assert!(put(&work, &format!("0 1 0 0 {} {}", b64(b"../x"), b64(b"x"))).is_err());
        assert!(put(&work, &format!("0 1 0 0 {} {}", b64(b"/etc/x"), b64(b"x"))).is_err());
        assert!(have(&work, &b64(b"..\\x\t1\t0\t0")).is_err());
        assert!(put(&work, &format!("0 1 0 0 {} {}", b64(b"big.bin"), b64(b"xy"))).is_err(), "past its size");
        // an empty file as the trimmed line carries it
        assert_eq!(put(&work, &format!("0 0 0 0 {}", b64(b"e2"))).unwrap(), r#"{"done":1}"#);
        assert_eq!(std::fs::read(work.join("e2")).unwrap(), b"");
        let r = link(&work, &format!("{} {}", b64(b"ln"), b64(b"a/b/one.txt"))).unwrap();
        assert!(r.contains("done") || r.contains("skipped"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A shipped file whose source mtime is older than the node's build artifacts must be rebuilt
    /// by the node's cargo: the node writes it with its own time (JITPROV: loaders built from old
    /// sources). The node still knows it holds that file as the source has it.
    #[test]
    fn a_shipped_file_older_than_the_artifacts_is_rebuilt() {
        let base = std::env::temp_dir().join(format!("devhub-ship-mtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let work = base.join("work");
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::write(work.join("Cargo.toml"), "[package]\nname = \"shipmtime\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n").unwrap();
        std::fs::write(work.join("src/main.rs"), "fn main() { println!(\"old\"); }\n").unwrap();
        let cargo = |args: &[&str]| std::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())).args(args).current_dir(&work).env("CARGO_TARGET_DIR", work.join("target")).env_remove("RUSTFLAGS").output().unwrap();
        assert!(cargo(&["build", "-q", "--offline"]).status.success());
        // the source on the Mac: new text, saved a day before the node's build
        let src = "fn main() { println!(\"new\"); }\n";
        let old_us = (std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as u64).saturating_sub(86_400_000_000);
        let before = std::time::SystemTime::now();
        let r = put(&work, &format!("0 {} {old_us} 0 {} {}", src.len(), b64(b"src/main.rs"), b64(src.as_bytes()))).unwrap();
        assert_eq!(r, r#"{"done":1}"#);
        let m = std::fs::metadata(work.join("src/main.rs")).unwrap().modified().unwrap();
        assert!(m >= before - std::time::Duration::from_secs(1), "written with the node's time, not the source's");
        let out = cargo(&["run", "-q", "--offline"]);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "new", "cargo rebuilt from the shipped source");
        // the same source again is held: nothing ships
        let man = b64(format!("src/main.rs\t{}\t{old_us}\t0", src.len()).as_bytes());
        assert_eq!(have(&work, &man).unwrap(), r#"{"need":[]}"#);
        // a restore of the file (a checkout writes it) makes it a miss again
        std::fs::write(work.join("src/main.rs"), "fn main() { println!(\"old\"); }\n").unwrap();
        assert_eq!(have(&work, &man).unwrap(), r#"{"need":[0]}"#);
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// The repositories of a tree pinned at `pin`: (dir, commit, path prefix in the tree). A nested one
/// the tree lacks is read in the user's checkout ([`crate::nested::checkout`]): a lane's runs pin
/// each followed one at its landed tip (11-19).
fn pinned_repos(root: &Path, pin: &super::Pin) -> Vec<(PathBuf, String, String)> {
    pin.repos().into_iter().map(|(name, sha, prefix)| {
        let dir = if prefix.is_empty() { root.to_path_buf() } else { crate::nested::checkout(root, name).unwrap_or_else(|| root.join(crate::nested::dir(name))) };
        (dir, sha.to_string(), prefix)
    }).collect()
}

/// Whether `path` (in the tree) belongs to the repository with `prefix` under `pin`: the makepad
/// side leaves each pinned nested repository's paths to it.
fn in_repo(pin: &super::Pin, prefix: &str, path: &str) -> bool {
    if prefix.is_empty() { pin.repo_of(path).0 == "makepad" } else { path.starts_with(prefix) }
}

/// The blob of the file at `path` in `tree` (a file or a symlink; None for nothing, a folder or a
/// gitlink: what the node's `relaxgit::bases` table holds).
fn blob_at(repo: &mut makepad_git::Repository, tree: &makepad_git::ObjectId, path: &str) -> Result<Option<makepad_git::ObjectId>, String> {
    let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    let mut at = *tree;
    for (i, name) in parts.iter().enumerate() {
        let t = repo.read_tree(&at).map_err(|e| format!("{path}: {e}"))?;
        let Some(e) = t.entries.iter().find(|e| e.name == *name) else { return Ok(None) };
        if i + 1 == parts.len() {
            return Ok((e.is_blob() || e.mode == 0o120000).then_some(e.oid));
        }
        if !e.is_tree() { return Ok(None); }
        at = e.oid;
    }
    Ok(None)
}

/// The pin's blob of each of `paths` ("new" where it has no file), per repository, read in process.
fn pin_blobs(root: &Path, pin: &super::Pin, paths: &[String]) -> Result<std::collections::HashMap<String, String>, String> {
    let mut blobs = std::collections::HashMap::new();
    for (dir, sha, prefix) in pinned_repos(root, pin) {
        let mine: Vec<&String> = paths.iter().filter(|p| in_repo(pin, &prefix, p)).collect();
        if mine.is_empty() { continue; }
        let found = crate::gitread::with(&dir, |p, repo| -> Result<Vec<Option<makepad_git::ObjectId>>, String> {
            let commit = crate::gitread::resolve(p, repo, &sha).ok_or_else(|| format!("{}: no commit {sha}", dir.display()))?;
            let tree = repo.read_commit(&commit).map_err(|e| format!("{sha}: {e}"))?.tree;
            mine.iter().map(|path| blob_at(repo, &tree, &path[prefix.len()..])).collect()
        }).ok_or_else(|| format!("{}: not a git repository", dir.display()))??;
        for (path, blob) in mine.into_iter().zip(found) {
            blobs.insert(path.clone(), blob.map_or_else(|| "new".to_string(), |b| b.to_hex()));
        }
    }
    Ok(blobs)
}

/// Reads a regular file's entry at the pin; no symlink in the path is followed (11-15).
fn with_pin_file<T>(root: &Path, pin: &super::Pin, path: &str, read: impl FnOnce(&mut makepad_git::Repository, &makepad_git::TreeEntry) -> Result<T, String>) -> Result<Option<T>, String> {
    if !inside(path) { return Err(format!("{path}: not a path inside the tree")); }
    for (dir, rev, prefix) in pinned_repos(root, pin) {
        if !in_repo(pin, &prefix, path) { continue; }
        return crate::gitread::with(&dir, |p, repo| {
            let commit = crate::gitread::resolve(p, repo, &rev).ok_or_else(|| format!("{path}: no commit {rev}"))?;
            let mut tree = repo.read_commit(&commit).map_err(|e| format!("{path}: {rev}: {e}"))?.tree;
            let mut parts = path[prefix.len()..].split('/').peekable();
            let mut part = prefix.trim_end_matches('/').to_string();
            while let Some(name) = parts.next() {
                if !part.is_empty() { part.push('/'); }
                part.push_str(name);
                let t = repo.read_tree(&tree).map_err(|e| format!("{path}: {rev}: {e}"))?;
                let Some(e) = t.entries.iter().find(|e| e.name == name) else { return Ok(None) };
                if e.mode == 0o120000 { return Err(format!("{path}: through the symlink {part} in {rev}, which a ship sends as a link")); }
                if e.is_gitlink() { return Err(format!("{path}: {part} in {rev} is a gitlink")); }
                if parts.peek().is_none() {
                    if !e.is_blob() { return Err(format!("{path}: {part} in {rev} is not a file")); }
                    return read(repo, e).map(Some);
                }
                if !e.is_tree() { return Err(format!("{path}: {part} in {rev} is not a folder")); }
                tree = e.oid;
            }
            Ok(None)
        }).ok_or_else(|| format!("{}: not a git repository", dir.display()))?;
    }
    Ok(None)
}

/// The pin's file bytes, never the worktree's; a missing entry is None (11-15).
pub fn pin_file(root: &Path, pin: &super::Pin, path: &str) -> Result<Option<Vec<u8>>, String> {
    with_pin_file(root, pin, path, |repo, e| repo.read_blob(&e.oid).map_err(|e| format!("{path}: {e}")))
}

/// The mode from the same tree entry as [`pin_file`], for staging its patched copy.
pub fn pin_mode(root: &Path, pin: &super::Pin, path: &str) -> Result<Option<u32>, String> {
    with_pin_file(root, pin, path, |_, e| Ok(e.mode))
}

/// The base blob of each shipped path at the pin, as `ship-done` sends them: `new` where the pin
/// has no file. Read in process: no git process per ship (two `ls-tree -r` of whole trees were).
pub fn bases_json(root: &Path, pin: &super::Pin, paths: &[String]) -> Result<String, String> {
    let blobs = pin_blobs(root, pin, paths)?;
    Ok(format!("{{{}}}", paths.iter().map(|p| format!("{}:{}", makepad_remote::json_str(p), makepad_remote::json_str(blobs.get(p).map_or("new", String::as_str)))).collect::<Vec<_>>().join(",")))
}

/// Current files and deletions against a fixed pin (a live run keeps that pin across saves), in
/// process: each tree's status (what differs from its HEAD, untracked files not ignored), and when
/// the lane committed since the pin, the files those commits changed. No git process.
pub fn uncommitted(root: &Path, pin: &super::Pin) -> Result<(Vec<String>, Vec<String>), String> {
    uncommitted_with(root, pin, |dir| {
        let e = |e: makepad_git::GitError| format!("{}: {e}", dir.display());
        let p = makepad_git::repository_paths(dir).map_err(e)?.ok_or_else(|| format!("{}: not a git worktree", dir.display()))?;
        let head = makepad_git::refs::resolve_head_in(&p.git_dir, &p.common_dir).map_err(e)?.to_hex();
        let status = crate::gitread::worktree(p).map_err(e)?.status().map_err(|err| format!("{}: status: {err}", dir.display()))?;
        Ok((head, status.entries.into_iter().map(|s| s.path).collect()))
    })
}

/// [`uncommitted`] from the master's file monitor: its dirty set of each tree, kept from file
/// events, instead of a status. A live ship asked it with six git processes, 0.2-1 s of the save ->
/// shipped time on the Mac (`git diff` against a commit re-reads a stale index each time).
#[cfg(feature = "checkout")]
pub fn uncommitted_seen(monitor: &crate::monitor::Monitor, root: &Path, pin: &super::Pin) -> Result<(Vec<String>, Vec<String>), String> {
    uncommitted_with(root, pin, |dir| {
        let d = monitor.dirty(dir)?;
        Ok((d.head, d.changed.into_iter().chain(d.deleted).collect()))
    })
}

/// `dirty(dir)`: a repository's HEAD and the paths that differ from it. Adds what changed between
/// the pin and that HEAD (the lane's commits since), then sorts by what is on disk: a file there
/// ships, a path gone is a deletion when the pin has it.
fn uncommitted_with(root: &Path, pin: &super::Pin, dirty: impl Fn(&Path) -> Result<(String, Vec<String>), String>) -> Result<(Vec<String>, Vec<String>), String> {
    let mut paths = std::collections::BTreeSet::new();
    // (a nested repository the tree lacks, read in the user's checkout, holds nothing of the lane's)
    for (dir, sha, prefix) in pinned_repos(root, pin).into_iter().filter(|(dir, _, _)| dir.starts_with(root)) {
        let (head, mut rel) = dirty(&dir)?;
        if head != sha {
            let id = |s: &str| makepad_git::ObjectId::from_hex(s).map_err(|e| format!("{s}: {e}"));
            let (from, to) = (id(&sha)?, id(&head)?);
            let changes = crate::gitread::with(&dir, |_, repo| repo.diff_commits(&from, &to).map_err(|e| format!("{}: {sha}..{head}: {e}", dir.display())))
                .ok_or_else(|| format!("{}: not a git repository", dir.display()))??;
            rel.extend(changes.into_iter().map(|c| match c {
                makepad_git::TreeChange::Added { path, .. } | makepad_git::TreeChange::Modified { path, .. } | makepad_git::TreeChange::Deleted { path, .. } => path,
            }));
        }
        paths.extend(rel.into_iter().map(|p| format!("{prefix}{p}")).filter(|p| in_repo(pin, &prefix, p) && !never_ships(p)));
    }
    let (mut changed, mut gone) = (Vec::new(), Vec::new());
    for p in paths {
        match std::fs::symlink_metadata(root.join(&p)) {
            Ok(m) if !m.is_dir() => changed.push(p),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => gone.push(p),
            Err(e) => return Err(format!("{p}: {e}")),
            _ => {}
        }
    }
    // a file added after the pin and gone again is no deletion of the pin's
    let blobs = pin_blobs(root, pin, &gone)?;
    let deleted = gone.into_iter().filter(|p| blobs.get(p).is_some_and(|b| b != "new")).collect();
    Ok((changed, deleted))
}
