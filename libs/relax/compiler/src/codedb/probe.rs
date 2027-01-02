//! Disposable projection of a desktop recipe. A checksum protects the bytes
//! against corruption. The caller still binds the seal to the live catalog,
//! host and build environment, and checks the selected root's length.
use super::{absent, digest, late_hash, AppRecipe, Error, InputKind, UNTRACKED_CALL};
use crate::codedb::{codec::{Pack, Unpack, Wire}, schema::{check_seal, ROOT_MAGIC}};
use crate::vfs;
use relax_base::{dirs::Anchors, fxhash::HashMap};
use relax_pool_wire::{recipe::AppSeal, Digest32, SourceFence, WireReader};
use std::borrow::Cow;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"MKPCDBP1";
const VERSION: u32 = 5;
type Time = (i64, u32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StatStamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime: Time,
    pub ctime: Time,
    /// On disk this is the directory bit of the enclosing file.
    pub directory: bool,
}

impl StatStamp {
    pub fn from_metadata(m: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self { dev: m.dev(), ino: m.ino(), len: m.len(), directory: m.is_dir(),
                mtime: (m.mtime(), m.mtime_nsec() as u32), ctime: (m.ctime(), m.ctime_nsec() as u32) }
        }
        #[cfg(not(unix))]
        {
            let time = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
            Self { dev: 0, ino: 0, len: m.len(), directory: m.is_dir(),
                mtime: (time.as_secs() as i64, time.subsec_nanos()), ctime: (0, 0) }
        }
    }

    pub fn modified(&self) -> Option<SystemTime> {
        let (s, ns) = self.mtime;
        let delta = Duration::from_secs(s.unsigned_abs());
        let base = if s >= 0 { UNIX_EPOCH.checked_add(delta) } else { UNIX_EPOCH.checked_sub(delta) };
        base?.checked_add(Duration::from_nanos(ns.into()))
    }

    fn mature(&self, at: Time) -> bool {
        let old = |(s, ns): Time| (s.saturating_add(2), ns) <= at;
        self.mtime.0 > 0 && old(self.mtime) && (!cfg!(unix) || old(self.ctime))
    }

    /// Only a stamp already mature when the proof was recorded can replace
    /// a content check. Waiting for the native stream must never age it in.
    pub(crate) fn matches_recorded(self, saved: Option<Self>, at: Time) -> bool {
        Some(self) == saved && self.mature(at)
    }
}

tagged! { #[derive(Hash)] EnvKind { 0 => Env, 1 => ConfigEnv, 2 => ScriptEnv } }

record! {
    EnvProbe {
        crate_idx: u32,
        kind: EnvKind,
        key: String,
        script_val: Option<String>,
        expected_digest: Option<Digest32>,
        expected_late_hash: Option<u128>,
    }
}

impl EnvProbe {
    fn verify(&self, config: &[(String, String)]) -> Result<(), Error> {
        let configured = || config.iter().find(|(k, _)| k == &self.key).map(|(_, v)| v.as_str());
        let process;
        let value = match self.kind {
            EnvKind::ConfigEnv => configured(),
            EnvKind::ScriptEnv => {
                process = crate::crates::process_env_before(&self.key);
                process.as_deref()
            }
            EnvKind::Env => match self.script_val.as_deref().or_else(configured) {
                Some(v) => Some(v),
                None => {
                    process = std::env::var(&self.key).ok();
                    process.as_deref()
                }
            },
        };
        check_content(value.map(str::as_bytes), self.expected_digest, self.expected_late_hash)
    }
}

/// What a change of an input's content means to the running program.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileRole {
    /// Rust text of the program: a save patches it.
    Source,
    /// Data its code reads with an include macro: a save patches the includer.
    Include,
    /// A package's `build.rs`: the program runs on, and a restart runs the script again.
    Script,
    /// Anything else the program was built from: only a restart takes its change.
    Build,
}

impl FileRole {
    pub(crate) fn of(kind: &InputKind, path: &str, present: bool) -> Self {
        match kind {
            _ if !present => Self::Build,
            InputKind::Source | InputKind::Module | InputKind::Include | InputKind::LateSource if path.ends_with(".rs") => Self::Source,
            InputKind::Include | InputKind::IncludeStr | InputKind::IncludeBytes => Self::Include,
            // Other files of this kind can be macro sources, whose expansions the program holds.
            InputKind::BuildScript if path.ends_with("/build.rs") => Self::Script,
            _ => Self::Build,
        }
    }

    /// The role of a file several crates or inputs name.
    pub(crate) fn join(self, other: Self) -> Self {
        match (self, other) {
            (a, b) if a == b => a,
            // The watcher lists every script among the root's sources too.
            (Self::Script, Self::Source) | (Self::Source, Self::Script) => Self::Script,
            _ => Self::Build,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeFile {
    pub anchored_name: String,
    pub directory: bool,
    pub confined_depth: u32,
    pub role: FileRole,
    pub content: Option<Digest32>,
    pub late_hash: Option<u128>,
    pub stamp: Option<StatStamp>,
}

const DIRECTORY: u8 = 1;
const SOURCE: u8 = 2;
const CONTENT: u8 = 4;
const LATE: u8 = 8;
const STAMP: u8 = 16;
const CONFINED: u8 = 32;
const SCRIPT: u8 = 64;
const INCLUDE: u8 = 128;

impl Wire for ProbeFile {
    // Unframed strings have a u64 byte count.
    const MIN: usize = 8 + 1 + Digest32::LEN + 16;

    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> {
        self.anchored_name.write(out, dict)?;
        let role = match self.role { FileRole::Source => SOURCE, FileRole::Script => SCRIPT, FileRole::Include => INCLUDE, FileRole::Build => 0 };
        out.push(self.directory as u8 * DIRECTORY | role | self.content.is_some() as u8 * CONTENT
            | self.late_hash.is_some() as u8 * LATE | self.stamp.is_some() as u8 * STAMP | (self.confined_depth != 0) as u8 * CONFINED);
        if self.confined_depth != 0 { self.confined_depth.write(out, dict)?; }
        self.content.unwrap_or(Digest32::ZERO).write(out, dict)?;
        self.late_hash.unwrap_or_default().write(out, dict)?;
        if let Some(s) = self.stamp {
            (s.dev, s.ino).write(out, dict)?;
            s.len.write(out, dict)?;
            (s.mtime, s.ctime).write(out, dict)?;
        }
        Ok(())
    }

    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> {
        let anchored_name = String::read(r, dict)?;
        let flags = r.u8()?;
        let directory = flags & DIRECTORY != 0;
        let role = match flags & (SOURCE | SCRIPT | INCLUDE) {
            0 => FileRole::Build,
            SOURCE => FileRole::Source,
            SCRIPT => FileRole::Script,
            INCLUDE => FileRole::Include,
            _ => return Err(Error::Corrupt("probe flags")),
        };
        let confined_depth = if flags & CONFINED != 0 { r.u32()? } else { 0 };
        let hash = Digest32::read(r, dict)?;
        let late = u128::read(r, dict)?;
        if flags & CONFINED != 0 && confined_depth == 0
            || (flags & CONTENT != 0) == hash.is_zero() || flags & LATE == 0 && late != 0 {
            return Err(Error::Corrupt("probe flags"));
        }
        let stamp = if flags & STAMP != 0 {
            Some(StatStamp { dev: r.u64()?, ino: r.u64()?, len: r.u64()?,
                mtime: Time::read(r, dict)?, ctime: Time::read(r, dict)?, directory })
        } else { None };
        Ok(Self { anchored_name, directory, confined_depth, role, stamp,
            content: (flags & CONTENT != 0).then_some(hash), late_hash: (flags & LATE != 0).then_some(late) })
    }
}

record! {
    ProbeIndex {
        seal: AppSeal,
        root_crate: u32,
        root_logical: Digest32,
        revisions_digest: Digest32,
        root_root_len: u64,
        recorded_at: Time,
        provided_host_key: Digest32,
        provided_host_names: Vec<String>,
        manifest_dir: String,
        crate_dirs: Vec<(String, String)>,
        root_script_env: Vec<(String, String)>,
        link_libs: Vec<(String, (bool, bool))>,
        link_search: Vec<String>,
        env_probes: Vec<EnvProbe>,
        files: Vec<ProbeFile>,
    }
}

#[derive(Debug)]
pub struct Verification {
    /// Unanchored, in the same order as the file rows and watch indices.
    pub paths: Vec<(String, Option<StatStamp>)>,
    pub(crate) anchors: Anchors,
    pub hashed_files: usize,
    pub needs_stamp_refresh: bool,
}

fn merge_late(old: &mut Option<u128>, new: Option<u128>) -> Result<(), Error> {
    if let Some(hash) = new {
        if old.replace(hash).is_some_and(|h| h != hash) { return Err(Error::Stale); }
    }
    Ok(())
}

impl ProbeIndex {
    /// Measure each path once, including inputs shared by multiple crates.
    /// The caller supplies the already resolved Cargo configuration and
    /// the same publisher sequence used to decode the root.
    pub fn from_recipe(seal: AppSeal, recipe: &AppRecipe, root_root_len: u64, workspace: &str,
        config: &[(String, String)], sequence: u64, current: impl FnOnce() -> u64) -> Result<(Self, Verification), Error> {
        recipe.validate()?;
        let host = recipe.provided_host.as_ref().ok_or(Error::Incompatible)?;
        let root = &recipe.crates[recipe.root as usize];
        let anchors = Anchors::current(&crate::std_dir());
        let mut revisions = Vec::new();
        let mut crate_dirs = Vec::new();
        let mut files = HashMap::<String, ProbeFile>::default();
        let mut env_probes = Vec::<EnvProbe>::new();
        for (i, c) in recipe.crates.iter().enumerate() {
            revisions.extend_from_slice(&c.id.revision.0);
            let script = |key: &str| c.script.env.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.clone());
            crate_dirs.push((c.name.clone(), script("CARGO_MANIFEST_DIR").unwrap_or_default()));
            let mut vars = HashMap::default();
            let inputs = c.probes.iter().map(|(k, v)| (&k.kind, &k.name, *v, None))
                .chain(c.script.out_dir.iter().map(|(name, d)| (&InputKind::OutDir, name, Some(*d), None)))
                .chain(c.late.iter().map(|(k, v)| (&k.input.kind, &k.input.name, v.content, Some(v.ledger_hash))));
            for (kind, name, content, late) in inputs {
                if let Some(kind) = kind.environment() {
                    let idx = *vars.entry((kind.clone(), name)).or_insert_with(|| {
                        let script_val = if kind == EnvKind::Env { script(name) } else { None };
                        env_probes.push(EnvProbe { crate_idx: i as u32, kind, key: name.clone(), script_val,
                            expected_digest: content, expected_late_hash: None });
                        env_probes.len() - 1
                    });
                    let probe = &mut env_probes[idx];
                    if probe.expected_digest != content { return Err(Error::Stale); }
                    merge_late(&mut probe.expected_late_hash, late)?;
                    continue;
                }
                if name == UNTRACKED_CALL { return Err(Error::Incompatible); }
                let path = vfs::normalize_path(&anchors.unanchored(name).ok_or(Error::Incompatible)?);
                let directory = kind.is_directory();
                let role = FileRole::of(kind, &path, content.is_some());
                let file = files.entry(path).or_insert_with_key(|path| ProbeFile {
                    anchored_name: anchors.anchored(path).unwrap_or_else(|| path.clone()),
                    directory, confined_depth: 0, role, content, late_hash: None, stamp: None,
                });
                if (directory, content) != (file.directory, file.content) { return Err(Error::Stale); }
                file.confined_depth = file.confined_depth.max(kind.confined_depth());
                file.role = file.role.join(role);
                merge_late(&mut file.late_hash, late)?;
            }
        }
        let mut files: Vec<_> = files.into_values().collect();
        files.sort_unstable_by(|a, b| a.anchored_name.cmp(&b.anchored_name));
        let mut index = Self {
            seal, root_crate: recipe.root, root_logical: root.id.logical, revisions_digest: digest(&revisions),
            root_root_len, recorded_at: (0, 0), provided_host_key: host.key,
            provided_host_names: host.entries.iter().map(|e| e.name.clone()).collect(),
            manifest_dir: crate_dirs[recipe.root as usize].1.clone(), crate_dirs,
            root_script_env: root.script.env.iter().filter_map(|(k, v)| Some((k.clone(), v.clone()?))).collect(),
            link_libs: root.script.link_libs.clone(), link_search: root.script.link_search.clone(), env_probes, files,
        };
        index.validate()?;
        let verified = index.verify_parallel(workspace, config, sequence, current)?;
        Ok((index, verified))
    }

    fn validate(&self) -> Result<(), Error> {
        check_seal(&self.seal, SourceFence { sequence: 0, seal: self.seal.source_seal })?;
        let root = self.crate_dirs.get(self.root_crate as usize).ok_or(Error::Corrupt("probe root"))?;
        if self.root_logical.is_zero() || self.revisions_digest.is_zero() || self.provided_host_key.is_zero()
            || self.root_root_len == 0 || root.1 != self.manifest_dir || self.recorded_at.1 >= 1_000_000_000
            || self.crate_dirs.iter().any(|(name, _)| name.is_empty()) || self.files.is_empty() {
            return Err(Error::Corrupt("probe summary"));
        }
        for var in &self.env_probes {
            if var.crate_idx as usize >= self.crate_dirs.len() || var.key.contains('\0')
                || var.expected_digest.is_some_and(|d| d.is_zero()) || var.kind != EnvKind::Env && var.script_val.is_some() {
                return Err(Error::Corrupt("probe environment"));
            }
        }
        let mut previous = None;
        for file in &self.files {
            if previous.is_some_and(|p| p >= &file.anchored_name) { return Err(Error::DuplicateKey); }
            previous = Some(&file.anchored_name);
            if file.anchored_name.is_empty() || file.anchored_name == UNTRACKED_CALL
                || file.content.is_some_and(|d| d.is_zero()) || file.role != FileRole::Build && (file.directory || file.confined_depth != 0 || file.content.is_none())
                || file.content.is_none() && (file.stamp.is_some() || file.late_hash.is_some_and(|h| h != late_hash(None)))
                || file.stamp.is_some_and(|s| s.directory != file.directory || s.mtime.1 >= 1_000_000_000 || s.ctime.1 >= 1_000_000_000) {
                return Err(Error::Corrupt("probe file"));
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        let mut out = MAGIC.to_vec();
        VERSION.put(&mut out)?;
        out.extend_from_slice(ROOT_MAGIC);
        self.put(&mut out)?;
        let checksum = digest(&out);
        out.extend_from_slice(&checksum.0);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let (data, trailer) = bytes.split_last_chunk::<32>().ok_or(Error::Truncated)?;
        let mut r = WireReader::new(data);
        if r.take(8)? != MAGIC { return Err(Error::BadMagic); }
        let version = r.u32()?;
        if version != VERSION { return Err(Error::UnknownVersion(version)); }
        if r.take(ROOT_MAGIC.len())? != ROOT_MAGIC { return Err(Error::BadMagic); }
        if digest(data).0 != *trailer { return Err(Error::BadChecksum); }
        let index = Self::get(&mut r)?;
        r.finish()?;
        index.validate()?;
        Ok(index)
    }

    /// Publish stamps only after all paths and the source fence agree. On
    /// failure the caller can discard the candidate without a partial refresh.
    pub fn verify_parallel(&mut self, workspace: &str, config: &[(String, String)], sequence: u64,
        current: impl FnOnce() -> u64) -> Result<Verification, Error> {
        for var in &self.env_probes { var.verify(config)?; }
        let started = now()?;
        let anchors = Anchors::current(&crate::std_dir());
        let mut paths = vec![(String::new(), None); self.files.len()];
        let hashed_files = self.verify_files(workspace, Some(&mut paths), |_, file| anchors.unanchored(&file.anchored_name))?;
        if current() != sequence { return Err(Error::Stale); }
        let needs_stamp_refresh = hashed_files != 0;
        if needs_stamp_refresh {
            let at = now()?;
            for (file, (_, stamp)) in self.files.iter_mut().zip(&paths) {
                // A slow pass must not age a racy observation into a stat hit.
                file.stamp = stamp.filter(|s| s.mature(started) || !s.mature(at));
            }
            self.recorded_at = at;
        }
        Ok(Verification { paths, anchors, hashed_files, needs_stamp_refresh })
    }

    /// After arming the native watch, recheck changed and still-racy inputs
    /// by content with the same rules as preflight. No new watch list needed.
    pub fn recheck_stamps_parallel(&self, workspace: &str, sequence: u64,
        current: impl FnOnce() -> u64) -> Result<(), Error> {
        let anchors = Anchors::current(&crate::std_dir());
        self.recheck_paths_parallel(workspace, sequence, current, |_, file| anchors.unanchored(&file.anchored_name))
    }

    /// The caller can borrow preflight's paths in row order if the checkout
    /// anchors still match. Only path expansion is skipped.
    pub(crate) fn recheck_paths_parallel<'a>(&'a self, workspace: &str, sequence: u64, current: impl FnOnce() -> u64,
        path_of: impl Fn(usize, &'a ProbeFile) -> Option<Cow<'a, str>> + Sync) -> Result<(), Error> {
        self.verify_files(workspace, None, path_of)?;
        if current() != sequence { return Err(Error::Stale); }
        Ok(())
    }

    fn verify_files<'a>(&'a self, workspace: &str, mut paths: Option<&mut [(String, Option<StatStamp>)]>,
        path_of: impl Fn(usize, &'a ProbeFile) -> Option<Cow<'a, str>> + Sync) -> Result<usize, Error> {
        // An overlay can cover a dependency outside the workspace.
        let disk = !vfs::is_virtual(workspace) && !vfs::recording() && !vfs::edits_enabled() && vfs::mounts_text().is_empty();
        let workers = crate::cache::pass_threads(self.files.len());
        let abort = AtomicBool::new(false);
        crate::pool::scope(|scope| {
            let mut handles = Vec::with_capacity(workers.saturating_sub(1));
            let mut count = 0;
            let size = self.files.len().div_ceil(workers).max(1);
            let mut chunks = self.files.chunks(size).enumerate();
            while let Some((chunk, files)) = chunks.next() {
                let mut slots = paths.as_mut().map(|rest| {
                    let (chunk, tail) = std::mem::take(rest).split_at_mut(files.len());
                    *rest = tail;
                    chunk
                });
                let (abort, path_of) = (&abort, &path_of);
                let mut worker = move || {
                    let _kept = crate::zone_alloc::kept();
                    let mut hashed = 0;
                    for (i, file) in files.iter().enumerate() {
                        if abort.load(Ordering::Relaxed) { break; }
                        let path = path_of(chunk * size + i, file).ok_or(Error::Incompatible)?;
                        let stamp = match file.verify(&path, disk, self.recorded_at, &mut hashed) {
                            Ok(stamp) => stamp,
                            Err(e) => { abort.store(true, Ordering::Relaxed); return Err(e); }
                        };
                        if let Some(paths) = &mut slots { paths[i] = (path.into_owned(), stamp); }
                    }
                    Ok(hashed)
                };
                if chunks.len() == 0 { count += worker()?; }
                else { handles.push(scope.spawn(worker)); }
            }
            for h in handles { count += h.join().map_err(|_| Error::Storage)??; }
            Ok(count)
        })
    }
}

fn now() -> Result<Time, Error> {
    let time = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| Error::Storage)?;
    Ok((time.as_secs() as i64, time.subsec_nanos()))
}

fn check_content(bytes: Option<&[u8]>, expected: Option<Digest32>, late: Option<u128>) -> Result<(), Error> {
    if bytes.map(digest) != expected || late.is_some_and(|hash| late_hash(bytes) != hash) { return Err(Error::Stale); }
    Ok(())
}

// A script can read a link's text. Following it would accept both a link
// to equal bytes and a dangling link in place of a negative observation.
fn no_link(path: &str) -> Result<Option<fs::Metadata>, Error> {
    let meta = absent(fs::symlink_metadata(path))?;
    if meta.as_ref().is_some_and(|m| !m.is_file() && !m.is_dir()) { return Err(Error::Stale); }
    Ok(meta)
}

fn component(path: &str) -> Result<Option<bool>, Error> {
    if !vfs::in_store(path) {
        let disk = if vfs::folder_mounted() { vfs::on_disk(path) } else { Cow::Borrowed(path) };
        return Ok(no_link(&disk)?.map(|m| m.is_dir()));
    }
    let meta = absent(vfs::metadata(path))?;
    if meta.as_ref().is_some_and(|m| m.is_symlink || !m.is_file && !m.is_dir) { return Err(Error::Stale); }
    Ok(meta.map(|m| m.is_dir))
}

fn parents(path: &str, depth: u32) -> Result<(), Error> {
    if depth <= 1 { return Ok(()); }
    let dirs: Vec<_> = std::path::Path::new(path).ancestors().skip(1).take(depth as usize - 1).collect();
    if dirs.len() != depth as usize - 1 { return Err(Error::Incompatible); }
    // A folder mount may start below a parent absent on disk.
    for dir in dirs.into_iter().rev() {
        if component(dir.to_str().ok_or(Error::Incompatible)?)? == Some(false) { return Err(Error::Stale); }
    }
    Ok(())
}

pub(crate) fn confined_kind(path: &str, depth: u32) -> Result<Option<bool>, Error> {
    parents(path, depth)?;
    component(path)
}

pub(crate) fn disk_stat(path: &str, depth: u32) -> Result<Option<fs::Metadata>, Error> {
    if depth == 0 { return absent(fs::metadata(path)); }
    parents(path, depth)?;
    no_link(path)
}

impl ProbeFile {
    fn verify(&self, path: &str, disk: bool, at: Time, hashed: &mut usize) -> Result<Option<StatStamp>, Error> {
        let stamp = if disk {
            let Some(meta) = disk_stat(path, self.confined_depth)? else {
                return if self.content.is_none() { Ok(None) } else { Err(Error::Stale) };
            };
            if self.content.is_none() || meta.is_dir() != self.directory { return Err(Error::Stale); }
            let live = StatStamp::from_metadata(&meta);
            if live.matches_recorded(self.stamp, at) { return Ok(Some(live)); }
            Some(live)
        } else {
            let directory = if self.confined_depth == 0 { absent(vfs::metadata(path))?.map(|m| m.is_dir) }
                else { confined_kind(path, self.confined_depth)? };
            let Some(directory) = directory else {
                return if self.content.is_none() { Ok(None) } else { Err(Error::Stale) };
            };
            if self.content.is_none() || directory != self.directory { return Err(Error::Stale); }
            None
        };
        let bytes = if self.directory {
            let entries = absent(vfs::read_dir(path))?.ok_or(Error::Stale)?;
            super::listing_bytes(&entries)?
        } else {
            absent(vfs::read_unheld(path))?.ok_or(Error::Stale)?
        };
        *hashed += 1;
        check_content(Some(&bytes), self.content, self.late_hash)?;
        if let Some(before) = stamp {
            let after = disk_stat(path, self.confined_depth)?.ok_or(Error::Stale)?;
            if StatStamp::from_metadata(&after) != before { return Err(Error::Stale); }
        }
        Ok(stamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codedb::{schema::test_root, CodeDbRoot, Input, LateInput, LateProof};
    use std::path::PathBuf;

    struct Tree(PathBuf);
    impl Drop for Tree {
        fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); }
    }

    impl Tree {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("relax-probe-{:x}", crate::pack::nonce()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn name(&self, name: &str) -> String { self.0.join(name).to_str().unwrap().into() }

        fn root(&self) -> CodeDbRoot {
            let path = self.name("main.rs");
            fs::write(&path, "old").unwrap();
            test_root(&path, b"old")
        }

        fn build(&self, root: &CodeDbRoot) -> (ProbeIndex, Verification) {
            ProbeIndex::from_recipe(root.seal, &root.recipe, root.encode().unwrap().len() as u64,
                self.0.to_str().unwrap(), &[], 4, || 4).unwrap()
        }
    }

    // Advance only the test's recording clock. Unix ctime cannot be backdated.
    fn mature(index: &mut ProbeIndex) {
        let last = index.files.iter().filter_map(|f| f.stamp).map(|s| s.mtime.max(s.ctime)).max().unwrap();
        index.recorded_at = (last.0 + 2, last.1);
    }

    fn verify(index: &mut ProbeIndex) -> Result<Verification, Error> {
        index.verify_parallel(".", &[], 4, || 4)
    }

    /// The shared library of the native dependencies is an input of the build receipt's kind
    /// (graph_inputs): no Rust file includes it, so its change needs a restart.
    #[test]
    fn a_native_library_is_a_build_input_and_included_data_is_not() {
        let role = |kind| FileRole::of(&kind, "/app/target/native/libdeps.dylib", true);
        assert_eq!(role(InputKind::BuildScript), FileRole::Build);
        assert_eq!(role(InputKind::IncludeBytes), FileRole::Include);
    }

    #[test]
    fn probe_roundtrip_deduplicates_crates_and_checks_every_byte() {
        let tree = Tree::new();
        let mut root = tree.root();
        let mut other = root.recipe.crates[0].clone();
        other.id.logical = digest(b"other");
        other.late.insert(LateInput { input: Input { kind: InputKind::Include, name: other.root.clone() },
            in_hole: true, in_items: false }, LateProof { content: Some(digest(b"old")), ledger_hash: late_hash(Some(b"old")),
            include_sites: Default::default() });
        root.recipe.crates.push(other);
        root.recipe.crates[0].script.env.push(("CARGO_MANIFEST_DIR".into(), Some(tree.name("app"))));
        let (mut index, v) = ProbeIndex::from_recipe(root.seal, &root.recipe, 123, ".", &[], 4, || 4).unwrap();
        assert_eq!((index.files.len(), v.hashed_files), (1, 1));
        assert_eq!(index.files[0].role, FileRole::Source);
        assert_eq!(index.files[0].late_hash, Some(late_hash(Some(b"old"))));
        assert_eq!(index.manifest_dir, tree.name("app"));
        let mut bytes = index.encode().unwrap();
        assert_eq!(&bytes[..8], MAGIC);
        assert_eq!(ProbeIndex::decode(&bytes), Ok(index.clone()));
        for i in 0..bytes.len() {
            assert!(ProbeIndex::decode(&bytes[..i]).is_err());
            bytes[i] ^= 1;
            assert!(ProbeIndex::decode(&bytes).is_err());
            bytes[i] ^= 1;
        }
        // An index beside a root of an older version starts nothing.
        for old in [b"MKPCDBR4", b"MKPCDBR6"] {
            let mut wrong_root = bytes.clone();
            wrong_root[12..20].copy_from_slice(old);
            let end = wrong_root.len() - 32;
            let wrong_sum = digest(&wrong_root[..end]);
            wrong_root[end..].copy_from_slice(&wrong_sum.0);
            assert_eq!(ProbeIndex::decode(&wrong_root), Err(Error::BadMagic));
        }
        let count = 12 + ROOT_MAGIC.len() + AppSeal::LEN + 4 + 64 + 8 + 12 + 32;
        bytes[count..count + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        let end = bytes.len() - 32;
        let sum = digest(&bytes[..end]);
        bytes[end..].copy_from_slice(&sum.0);
        assert_eq!(ProbeIndex::decode(&bytes), Err(Error::Overflow));
        index.files[0].late_hash = Some(0);
        index.files[0].stamp = None;
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        root.recipe.crates[1].probes.values_mut().next().unwrap().replace(digest(b"conflict"));
        assert_eq!(ProbeIndex::from_recipe(root.seal, &root.recipe, 123, ".", &[], 4, || 4).unwrap_err(), Error::Stale);
    }

    #[test]
    fn stat_hit_refresh_and_racy_same_tick_overwrite() {
        let tree = Tree::new();
        let (mut index, first) = tree.build(&tree.root());
        let path = &first.paths[0].0;
        assert_eq!(first.hashed_files, 1);
        mature(&mut index);
        let hit = verify(&mut index).unwrap();
        assert_eq!(hit.hashed_files, 0);
        assert!(!hit.needs_stamp_refresh);
        assert_eq!(hit.paths, first.paths);
        assert_eq!(index.verify_parallel(".", &[], 4, || 5).unwrap_err(), Error::Stale);
        let stamp = index.files[0].stamp.unwrap();
        index.recorded_at = stamp.mtime;
        let racy = verify(&mut index).unwrap();
        assert_eq!(racy.hashed_files, 1);
        assert!(racy.needs_stamp_refresh);
        fs::write(path, "new").unwrap();
        fs::File::options().write(true).open(path).unwrap().set_modified(stamp.modified().unwrap()).unwrap();
        let live = StatStamp::from_metadata(&fs::metadata(path).unwrap());
        assert_eq!((live.len, live.mtime), (stamp.len, stamp.mtime));
        // Simulate the worst coarse clock: ctime also has not ticked.
        index.files[0].stamp = Some(live);
        index.recorded_at = live.mtime;
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        assert_eq!(index.recheck_stamps_parallel(".", 4, || 4), Err(Error::Stale));
    }

    #[test]
    fn replacement_resize_removal_and_change_time_invalidate() {
        let tree = Tree::new();
        let (mut index, v) = tree.build(&tree.root());
        let path = &v.paths[0].0;
        mature(&mut index);
        let saved = index.files[0].stamp.unwrap();
        fs::write(path, "longer").unwrap();
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        fs::remove_file(path).unwrap();
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        fs::create_dir(path).unwrap();
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        fs::remove_dir(path).unwrap();
        fs::write(path, "new").unwrap();
        #[cfg(unix)]
        {
            // Isolate each field even on filesystems that recycle inode numbers.
            let live = StatStamp::from_metadata(&fs::metadata(path).unwrap());
            index.files[0].stamp = Some(StatStamp { ctime: (live.ctime.0 - 1, live.ctime.1), ..live });
            mature(&mut index);
            assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
            index.files[0].stamp = Some(StatStamp { ino: live.ino ^ 1, ..live });
            mature(&mut index);
            assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        }
        index.files[0].stamp = Some(saved);
        fs::write(path, "old").unwrap();
        index.files[0].stamp.as_mut().unwrap().len += 1;
        assert!(verify(&mut index).unwrap().needs_stamp_refresh);
    }

    #[test]
    fn negative_and_directory_probes_detect_new_entries() {
        let tree = Tree::new();
        let mut root = tree.root();
        let absent = tree.name("optional.rs");
        let dir = tree.name("output");
        fs::create_dir(&dir).unwrap();
        let inputs = &mut root.recipe.crates[0].probes;
        inputs.insert(Input { name: absent.clone(), kind: InputKind::Module }, None);
        inputs.insert(Input { name: dir.clone(), kind: InputKind::Directory }, Some(digest(b"")));
        let (mut index, _) = tree.build(&root);
        fs::write(&absent, "").unwrap();
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        fs::remove_file(absent).unwrap();
        fs::write(tree.name("output/item"), "x").unwrap();
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
    }

    #[test]
    fn overlay_outside_workspace_bypasses_mature_disk_stamp() {
        isolated_test!(overlay_outside_workspace_bypasses_mature_disk_stamp);
        let tree = Tree::new();
        let other = Tree::new();
        let (mut index, _) = tree.build(&tree.root());
        mature(&mut index);
        fs::write(other.name("main.rs"), "new").unwrap();
        vfs::mount_folder(tree.0.to_str().unwrap(), &other.0);
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        fs::write(other.name("main.rs"), "old").unwrap();
        let full = verify(&mut index).unwrap();
        assert_eq!(full.hashed_files, 1);
        assert_eq!(full.paths[0].1, None);
        assert_eq!(index.files[0].stamp, None);
    }

    #[cfg(unix)]
    #[test]
    fn confined_script_checks_inside_a_mount_below_an_absent_parent() {
        isolated_test!(confined_script_checks_inside_a_mount_below_an_absent_parent);
        let tree = Tree::new();
        let other = Tree::new();
        let mount = tree.name("absent/shared");
        fs::create_dir(other.name("nested")).unwrap();
        fs::write(other.name("nested/table"), "same").unwrap();
        vfs::mount_folder(&mount, &other.0);
        let path = format!("{mount}/nested/table");
        assert_eq!(confined_kind(&path, 5), Ok(Some(false)));
        fs::rename(other.name("nested"), other.name("original")).unwrap();
        std::os::unix::fs::symlink("original", other.name("nested")).unwrap();
        assert_eq!(confined_kind(&path, 5), Err(Error::Stale));
    }

    #[cfg(unix)]
    #[test]
    fn negative_probe_distinguishes_storage_error_from_absence() {
        let tree = Tree::new();
        let mut root = tree.root();
        let path = tree.name("loop");
        let probe = Input { name: path.clone(), kind: InputKind::Module };
        root.recipe.crates[0].probes.insert(probe, None);
        let (mut index, _) = tree.build(&root);
        std::os::unix::fs::symlink("loop", path).unwrap();
        assert_eq!(verify(&mut index).unwrap_err(), Error::Storage);
    }

    #[test]
    fn changed_environment_invalidates_before_stat() {
        isolated_test!(changed_environment_invalidates_before_stat);
        let tree = Tree::new();
        let mut root = tree.root();
        let key = "RELAX_TEST_CODEDB_PROBE_VALUE";
        std::env::set_var(key, "initial");
        root.recipe.crates[0].probes.insert(Input { kind: InputKind::Environment, name: key.into() }, Some(digest(b"initial")));
        let (mut index, _) = tree.build(&root);
        std::env::set_var(key, "changed");
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        let config = [(key.to_owned(), "initial".into())];
        index.verify_parallel(".", &config, 4, || 4).unwrap();
        index.env_probes[0].kind = EnvKind::ConfigEnv;
        std::env::set_var(key, "initial");
        assert_eq!(verify(&mut index).unwrap_err(), Error::Stale);
        // A build script declares its process input independently of
        // identically named rustc-env outputs and Cargo's [env].
        root.recipe.crates[0].script.env.push((key.into(), Some("initial".into())));
        root.recipe.crates[0].probes.insert(Input { kind: InputKind::ScriptEnvironment, name: key.into() }, Some(digest(b"initial")));
        let (index, _) = tree.build(&root);
        let mut index = ProbeIndex::decode(&index.encode().unwrap()).unwrap();
        assert_eq!(index.env_probes.len(), 2);
        std::env::set_var(key, "changed");
        assert_eq!(index.verify_parallel(".", &config, 4, || 4).unwrap_err(), Error::Stale);
    }

    #[test]
    fn warm_stat_pass_over_3000_files() {
        let tree = Tree::new();
        let mut root = tree.root();
        let content = digest(b"x");
        for i in 1..3000 {
            let name = tree.name(&format!("{i}.rs"));
            fs::write(&name, "x").unwrap();
            root.recipe.crates[0].probes.insert(Input { kind: InputKind::Source, name }, Some(content));
        }
        let (mut index, first) = tree.build(&root);
        assert_eq!(first.hashed_files, 3000);
        mature(&mut index);
        let start = std::time::Instant::now();
        let verified = verify(&mut index).unwrap();
        let elapsed = start.elapsed();
        assert_eq!((verified.paths.len(), verified.hashed_files), (3000, 0));
        let start = std::time::Instant::now();
        index.recheck_stamps_parallel(".", 4, || 4).unwrap();
        let recheck = start.elapsed();
        let start = std::time::Instant::now();
        index.recheck_paths_parallel(".", 4, || 4, |i, file| {
            assert!(std::ptr::eq(file, &index.files[i]));
            Some(Cow::Borrowed(verified.paths[i].0.as_str()))
        }).unwrap();
        eprintln!("3000 files, verify {elapsed:?}, recheck {recheck:?}, using preflight paths {:?}", start.elapsed());
        assert!(elapsed < Duration::from_millis(30), "3000 warm stats took {elapsed:?}");
    }
}
