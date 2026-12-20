//! Portable manifest-first storage shared by MakepadOS and the host layouts.

use crate::host::{Layout, Volume};
use crate::paths::{measure, metadata, move_exclusive, source, sync_dir, with_suffix};
use crate::quarantine;
use crate::{EmptyProgress, RestoreConflictPolicy, TrashContext, TrashEntry, TrashError, TrashReceipt, TrashSummary};
use makepad_micro_serde::*;
use std::collections::HashSet;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// A primary Trash and, on MakepadOS, the per-user Trash on each mounted volume.
#[derive(Clone, Debug)]
pub struct TrashStore {
    pub(crate) primary: Volume,
    pub(crate) mounts: Option<(PathBuf, u32)>,
}

type Position = Option<(f64, f64)>;

#[derive(SerJson, DeJson)]
pub struct Manifest {
    pub version: u32,
    pub id: String,
    pub original_path: String,
    pub original_name: String,
    pub trashed_at_unix: i64,
    pub size_bytes: u64,
    pub item_count: u64,
    pub is_dir: bool,
    pub source_mount_id: u64,
    pub desktop_pos: Position,
    pub source_inode: Option<u64>,
}

fn inode(meta: &Metadata) -> Option<u64> {
    #[cfg(all(unix, not(makepad_os)))]
    {
        Some(meta.ino())
    }
    #[cfg(any(not(unix), makepad_os))]
    {
        let _ = meta;
        None
    }
}

impl Manifest {
    fn new(path: &Path, meta: &Metadata, mount_id: u64, ctx: TrashContext) -> Result<Self, TrashError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let id = format!("{mount_id:x}-{:x}-{:x}-{sequence:x}", now.as_nanos(), std::process::id());
        let original_path = path.to_str().ok_or_else(|| TrashError::invalid(path, "Non-UTF-8 path"))?;
        let original_name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| TrashError::ProtectedPath(path.into()))?;
        if ctx.desktop_pos.is_some_and(|(x, y)| !x.is_finite() || !y.is_finite()) {
            return Err(TrashError::invalid(path, "Invalid desktop position"));
        }
        let (size_bytes, item_count) = measure(path, meta)?;
        Ok(Self {
            version: 1,
            id,
            original_path: original_path.into(),
            original_name: original_name.into(),
            trashed_at_unix: now.as_secs() as i64,
            size_bytes,
            item_count,
            is_dir: meta.is_dir(),
            source_mount_id: mount_id,
            desktop_pos: ctx.desktop_pos,
            source_inode: inode(meta),
        })
    }

    fn entry(self, volume: &Volume, trashed_path: PathBuf) -> TrashEntry {
        TrashEntry {
            id: self.id,
            display_name: self.original_name,
            original_path: self.original_path.into(),
            trashed_path,
            trashed_at_unix: self.trashed_at_unix,
            size_bytes: self.size_bytes,
            item_count: self.item_count,
            is_dir: self.is_dir,
            source_mount_id: self.source_mount_id,
            volume_label: volume.label.clone(),
            desktop_pos: self.desktop_pos,
        }
    }

    fn stored_name(&self, n: u64) -> String {
        if n == 0 {
            return self.original_name.clone();
        }
        let t = self.trashed_at_unix.rem_euclid(86400);
        let time = format!("{:02}-{:02}-{:02}", t / 3600, t / 60 % 60, t % 60);
        let suffix = if n == 1 { time } else { format!("{time} ({n})") };
        with_suffix(&self.original_name, &suffix)
    }
}

// The MakepadOS shim validates descriptors for flock but does not yet exclude
// other workers. Hold its name in memory only, never the mutex across I/O.
#[cfg(makepad_os)]
static ACTIVE: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

struct LockedManifest {
    file: File,
    #[cfg(makepad_os)]
    path: PathBuf,
}

#[cfg(makepad_os)]
impl Drop for LockedManifest {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.path);
    }
}

impl LockedManifest {
    fn acquire(file: File, path: &Path) -> Result<Self, TrashError> {
        #[cfg(makepad_os)]
        if !ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).insert(path.into()) {
            return Err(TrashError::NotFound(path.into()));
        }
        let held = Self {
            file,
            #[cfg(makepad_os)]
            path: path.into(),
        };
        held.file.lock().map_err(|e| TrashError::io(path, e))?;
        // A recovery scan can win the lock between create_new and lock.
        let current = metadata(path)?;
        let opened = held.file.metadata().map_err(|e| TrashError::io(path, e))?;
        if inode(&opened) != inode(&current) || !current.is_file() {
            return Err(TrashError::NotFound(path.into()));
        }
        Ok(held)
    }
}

fn remove_info(info: &Path) -> Result<(), TrashError> {
    fs::remove_file(info).map_err(|e| TrashError::io(info, e))?;
    if let Some(parent) = info.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

impl Volume {
    fn publish(&self, path: &Path, manifest: Manifest) -> Result<TrashReceipt, TrashError> {
        let json = manifest.serialize_json();
        let contents = match self.layout {
            #[cfg(any(test, all(target_os = "linux", not(makepad_os))))]
            Layout::Freedesktop => crate::freedesktop::encode(&manifest, &json),
            _ => json,
        };
        let files = self.files();
        let info = self.info();
        let mut compact = false;
        for n in 0u64.. {
            let name = if compact { format!("{}-{n}", manifest.id) } else { manifest.stored_name(n) };
            // The payload directory keeps its sidecars under this name.
            if name.eq_ignore_ascii_case(quarantine::SIDECAR_DIR) {
                continue;
            }
            let sidecar = info.join(format!("{}{}", name, self.suffix()));
            let target = files.join(name);
            let file = match OpenOptions::new().write(true).create_new(true).open(&sidecar) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                // A legal original name can exceed NAME_MAX with the manifest suffix.
                Err(e) if !compact && e.kind() == io::ErrorKind::InvalidFilename => {
                    compact = true;
                    continue;
                }
                Err(e) => return Err(TrashError::io(&sidecar, e)),
            };
            let mut locked = match LockedManifest::acquire(file, &sidecar) {
                Ok(locked) => locked,
                Err(TrashError::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            let write = locked.file.write_all(contents.as_bytes()).and_then(|_| locked.file.sync_all())
                .map_err(|e| TrashError::io(&sidecar, e))
                .and_then(|_| sync_dir(&info));
            if let Err(e) = write {
                remove_info(&sidecar)?;
                return Err(e);
            }
            if let Err(e) = move_exclusive(path, &target, manifest.is_dir) {
                remove_info(&sidecar)?;
                if e.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(TrashError::io(path, e));
            }
            // Once rename succeeds, retain the receipt even on a directory sync failure.
            sync_dir(&files)?;
            if let Some(parent) = path.parent() {
                sync_dir(parent)?;
            }
            return Ok(TrashReceipt { entry: manifest.entry(self, target) });
        }
        Err(TrashError::VolumeTrashUnavailable(self.root.clone()))
    }

    fn read(&self, info: &Path) -> Result<Option<(LockedManifest, TrashEntry)>, TrashError> {
        let Some(name) = info.file_name().and_then(|n| n.to_str()).and_then(|s| s.strip_suffix(self.suffix())) else {
            return Ok(None);
        };
        if name.is_empty() || name == "." || name == ".." || !metadata(info)?.is_file() {
            return Ok(None);
        }
        let file = File::open(info).map_err(|e| TrashError::io(info, e))?;
        let mut locked = LockedManifest::acquire(file, info)?;
        let payload = self.files().join(name);
        let meta = match metadata(&payload) {
            Ok(meta) => meta,
            Err(TrashError::NotFound(_)) => {
                // Other desktops reserve .trashinfo before moving too, without our lock.
                #[cfg(any(test, all(target_os = "linux", not(makepad_os))))]
                if self.layout == Layout::Freedesktop {
                    let mut text = Vec::new();
                    locked.file.read_to_end(&mut text).map_err(|e| TrashError::io(info, e))?;
                    if !text.split(|b| *b == b'\n').any(|line| line.starts_with(b"X-Makepad=")) {
                        return Ok(None);
                    }
                }
                quarantine::discard(&payload);
                remove_info(info)?;
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let mut text = String::new();
        locked.file.read_to_string(&mut text).map_err(|e| TrashError::io(info, e))?;
        let manifest = match self.layout {
            #[cfg(any(test, all(target_os = "linux", not(makepad_os))))]
            Layout::Freedesktop => crate::freedesktop::decode(&text, info, &payload, &meta, self.mount_id)?,
            _ => Manifest::deserialize_json_strict(&text)
                .map_err(|_| TrashError::invalid(info, "Invalid Trash manifest"))?,
        };
        if manifest.version != 1 || manifest.id.is_empty()
            || !Path::new(&manifest.original_path).is_absolute()
            || Path::new(&manifest.original_path).file_name() != Some(manifest.original_name.as_ref())
        {
            return Err(TrashError::invalid(info, "Inconsistent Trash manifest"));
        }
        // A host may have taken the original payload and reused its filename.
        if matches!((manifest.source_inode, inode(&meta)), (Some(old), Some(new)) if old != new) {
            return Ok(None);
        }
        Ok(Some((locked, manifest.entry(self, payload))))
    }
}

impl TrashStore {
    /// Use the portable files/ and info/ layout on a single volume.
    pub fn with_root(trash_root: PathBuf, volume_label: String, mount_id: u64) -> Self {
        Self {
            primary: Volume { root: trash_root, label: volume_label, mount_id, layout: Layout::Portable },
            mounts: None,
        }
    }

    /// Move the final directory entry itself, including when it is a dangling symlink.
    pub fn trash(&self, path: impl AsRef<Path>, ctx: TrashContext) -> Result<TrashReceipt, TrashError> {
        let path = source(path.as_ref())?;
        let volume = self.volume(&path);
        volume.guard(&path)?;
        let meta = metadata(&path)?;
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            if meta.dev() != metadata(parent)?.dev() {
                return Err(TrashError::ProtectedPath(path));
            }
        }
        volume.directories(true)?;
        #[cfg(unix)]
        if meta.dev() != metadata(&volume.files())?.dev() {
            return Err(TrashError::VolumeTrashUnavailable(volume.root));
        }
        let manifest = Manifest::new(&path, &meta, volume.mount_id, ctx)?;
        volume.publish(&path, manifest)
    }

    fn scan(&self, mut visit: impl FnMut(TrashEntry)) -> Result<(), TrashError> {
        for volume in self.volumes()? {
            if !volume.directories(false)? {
                continue;
            }
            let info = volume.info();
            for item in fs::read_dir(&info).map_err(|e| TrashError::io(&info, e))? {
                let path = item.map_err(|e| TrashError::io(&info, e))?.path();
                match volume.read(&path) {
                    Ok(Some((_, entry))) => visit(entry),
                    Ok(None) | Err(TrashError::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    /// Newest entries first. Recover missing payloads even when the manifest
    /// write was interrupted before its first byte.
    pub fn list(&self) -> Result<Vec<TrashEntry>, TrashError> {
        let mut entries = Vec::new();
        self.scan(|entry| entries.push(entry))?;
        entries.sort_unstable_by(|a, b| {
            b.trashed_at_unix.cmp(&a.trashed_at_unix).then_with(|| b.id.cmp(&a.id))
        });
        Ok(entries)
    }

    pub fn summary(&self) -> Result<TrashSummary, TrashError> {
        let mut summary = TrashSummary { item_count: 0, total_bytes: 0, is_empty: true };
        self.scan(|entry| {
            summary.item_count += 1;
            summary.total_bytes += entry.size_bytes;
            summary.is_empty = false;
        })?;
        Ok(summary)
    }

    fn claim(&self, entry: &TrashEntry) -> Result<(LockedManifest, PathBuf), TrashError> {
        let volume = self.volume(&entry.trashed_path);
        let name = entry.trashed_path.file_name().and_then(|n| n.to_str())
            .ok_or_else(|| TrashError::NotFound(entry.trashed_path.clone()))?;
        let info = volume.info().join(format!("{}{}", name, volume.suffix()));
        if volume.directories(false)? {
            if let Some((file, current)) = volume.read(&info)? {
                if current == *entry {
                    return Ok((file, info));
                }
            }
        }
        Err(TrashError::NotFound(entry.trashed_path.clone()))
    }

    /// Restore the entry and return its actual destination and saved desktop coordinates.
    pub fn put_back(&self, entry_id: &str, policy: RestoreConflictPolicy) -> Result<(PathBuf, Position), TrashError> {
        let mut found = None;
        self.scan(|entry| {
            if entry.id == entry_id {
                found = Some(entry);
            }
        })?;
        let entry = found.ok_or_else(|| TrashError::NotFound(entry_id.into()))?;
        let (_claim, info) = self.claim(&entry)?;
        let volume = self.volume(&entry.trashed_path);
        let original = &entry.original_path;
        if self.volume(original).root != volume.root {
            return Err(TrashError::VolumeTrashUnavailable(original.clone()));
        }
        volume.restore_parent(original)?;
        let mut destination = original.clone();
        let mut attempt = 0u64;
        loop {
            match move_exclusive(&entry.trashed_path, &destination, entry.is_dir) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match policy {
                    RestoreConflictPolicy::KeepBoth => {
                        attempt += 1;
                        let suffix = if attempt == 1 { "(restored)".to_string() } else { format!("(restored {attempt})") };
                        destination = original.with_file_name(with_suffix(&entry.display_name, &suffix));
                    }
                    RestoreConflictPolicy::ReplaceSafely if attempt == 0 => {
                        self.trash(original, TrashContext { source_surface: "restore", desktop_pos: None })?;
                        attempt += 1;
                    }
                    _ => return Err(TrashError::DestinationExists(destination)),
                },
                Err(e) => return Err(TrashError::io(&destination, e)),
            }
        }
        if let Some(parent) = destination.parent() {
            sync_dir(parent)?;
        }
        sync_dir(&volume.files())?;
        remove_info(&info)?;
        Ok((destination, entry.desktop_pos))
    }

    /// Empty the selected entries (all for None) on the caller's file worker.
    /// Cancellation leaves the remaining entries intact, with progress after each deletion.
    pub fn empty_trash(
        &self,
        ids: Option<&[String]>,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(EmptyProgress),
    ) -> Result<(), TrashError> {
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        let selected = ids.map(|ids| ids.iter().collect::<HashSet<_>>());
        let mut entries = Vec::new();
        self.scan(|entry| {
            if selected.as_ref().is_none_or(|ids| ids.contains(&entry.id)) {
                entries.push(entry);
            }
        })?;
        let total_items = entries.len() as u64;
        let mut reclaimed_bytes = 0;
        for (index, entry) in entries.into_iter().enumerate() {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let (claim, info) = self.claim(&entry)?;
            let path = &entry.trashed_path;
            let meta = metadata(path)?;
            let (bytes, _) = measure(path, &meta)?;
            if meta.is_dir() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            }.map_err(|e| TrashError::io(path, e))?;
            quarantine::discard(path);
            if let Some(parent) = path.parent() {
                sync_dir(parent)?;
            }
            remove_info(&info)?;
            drop(claim);
            reclaimed_bytes += bytes;
            on_progress(EmptyProgress {
                deleted_items: index as u64 + 1,
                total_items,
                reclaimed_bytes,
                current_name: entry.display_name,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_rename_rolls_back_both_reservations() {
        let root = std::env::temp_dir().join(format!("trash-rollback-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let store = TrashStore::with_root(root.clone(), "Test".into(), 1);
        store.primary.directories(true).unwrap();
        let path = root.join("source");
        fs::write(&path, b"moving").unwrap();
        let manifest = Manifest::new(&path, &metadata(&path).unwrap(), 1, TrashContext::default()).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(matches!(store.primary.publish(&path, manifest), Err(TrashError::NotFound(_))));
        assert_eq!(fs::read_dir(store.primary.info()).unwrap().count(), 0);
        assert_eq!(fs::read_dir(store.primary.files()).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }
}
