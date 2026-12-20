use crate::makepados::TrashStore;
use crate::TrashError;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Portable,
    #[cfg(any(test, all(target_os = "macos", not(makepad_os))))]
    Mac,
    #[cfg(any(test, all(target_os = "linux", not(makepad_os))))]
    Freedesktop,
}

/// A single volume's namespace. The payload and its manifest stay on this volume.
#[derive(Clone, Debug)]
pub(crate) struct Volume {
    pub root: PathBuf,
    pub label: String,
    pub mount_id: u64,
    pub layout: Layout,
}

impl Volume {
    pub fn files(&self) -> PathBuf {
        match self.layout {
            #[cfg(any(test, all(target_os = "macos", not(makepad_os))))]
            Layout::Mac => self.root.clone(),
            _ => self.root.join("files"),
        }
    }

    pub fn info(&self) -> PathBuf {
        match self.layout {
            #[cfg(any(test, all(target_os = "macos", not(makepad_os))))]
            Layout::Mac => self.root.join(".makepad_trashinfo"),
            _ => self.root.join("info"),
        }
    }

    pub fn suffix(&self) -> &'static str {
        match self.layout {
            #[cfg(any(test, all(target_os = "linux", not(makepad_os))))]
            Layout::Freedesktop => ".trashinfo",
            _ => ".trashinfo.json",
        }
    }

    fn mounted(mount: &Path, uid: u32) -> Self {
        let label = mount.file_name().unwrap_or_default().to_string_lossy().into_owned();
        Self {
            root: mount.join(".Trashes").join(uid.to_string()),
            label,
            mount_id: device(mount),
            layout: Layout::Portable,
        }
    }
}

fn device(path: &Path) -> u64 {
    #[cfg(unix)]
    if let Ok(meta) = path.metadata() {
        return meta.dev();
    }
    let _ = path;
    0
}

#[cfg(not(makepad_os))]
fn location(key: &str) -> Result<PathBuf, TrashError> {
    std::env::var_os(key).map(PathBuf::from).filter(|path| path.is_absolute())
        .ok_or_else(|| TrashError::VolumeTrashUnavailable(key.into()))
}

impl TrashStore {
    /// Select the platform layout without creating directories or touching user files.
    pub fn system() -> Result<Self, TrashError> {
        #[cfg(makepad_os)]
        {
            let uid = std::env::var("UID").ok().and_then(|id| id.parse().ok()).unwrap_or(1000);
            let mut store = Self::with_root("/home/.Trash".into(), "MakepadOS".into(), device(Path::new("/home")));
            store.mounts = Some(("/mnt".into(), uid));
            Ok(store)
        }
        #[cfg(not(makepad_os))]
        {
            #[cfg(target_os = "macos")]
            let (base, root, layout) = {
                let home = location("HOME")?;
                let root = home.join(".Trash");
                (home, root, Layout::Mac)
            };
            #[cfg(target_os = "linux")]
            let (base, root, layout) = {
                let data = location("XDG_DATA_HOME").or_else(|_| location("HOME").map(|p| p.join(".local/share")))?;
                let root = data.join("Trash");
                (data, root, Layout::Freedesktop)
            };
            #[cfg(target_os = "windows")]
            let (base, root, layout) = {
                let base = location("LOCALAPPDATA")?;
                let root = base.join("Makepad/Trash");
                (base, root, Layout::Portable)
            };
            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            let (base, root, layout) = {
                let base = location("HOME")?;
                let root = base.join(".Trash");
                (base, root, Layout::Portable)
            };
            let mount_id = base.ancestors().find(|p| p.exists()).map(device).unwrap_or(0);
            let mut store = Self::with_root(root, "Home".into(), mount_id);
            store.primary.layout = layout;
            Ok(store)
        }
    }

    pub(crate) fn volume(&self, path: &Path) -> Volume {
        if let Some((mounts, uid)) = &self.mounts {
            if let Ok(relative) = path.strip_prefix(mounts) {
                if let Some(std::path::Component::Normal(name)) = relative.components().next() {
                    return Volume::mounted(&mounts.join(name), *uid);
                }
            }
        }
        self.primary.clone()
    }

    pub(crate) fn volumes(&self) -> Result<Vec<Volume>, TrashError> {
        let mut volumes = vec![self.primary.clone()];
        let Some((mounts, uid)) = &self.mounts else { return Ok(volumes) };
        let entries = match fs::read_dir(mounts) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(volumes),
            Err(e) => return Err(TrashError::io(mounts, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| TrashError::io(mounts, e))?;
            if entry.file_type().map_err(|e| TrashError::io(&entry.path(), e))?.is_dir() {
                volumes.push(Volume::mounted(&entry.path(), *uid));
            }
        }
        Ok(volumes)
    }
}
