//! Translation between the host's workspace directory and the guest's
//! `/workspace`, where virtio-fs shows it.
//!
//! Only what lies inside the workspace translates, both as written and with
//! every symlink on the way resolved, and `/secrets` never does. The answer
//! describes the file system at the time of the call; it is no lock on it.

#![forbid(unsafe_code)]

use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Where the guest sees the workspace.
pub const GUEST_ROOT: &str = "/workspace";
/// Never translated, in either direction.
const SECRETS: &str = "/secrets";

/// Why a path does not translate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    NotAbsolute,
    /// The path holds a `..`.
    Traversal,
    /// The path is outside the workspace.
    Unmapped,
    /// The path names `/secrets`.
    Secrets,
    /// A symlink leads out of the workspace, or to nothing.
    Escapes,
    /// The path cannot be written as a guest path.
    NotUtf8,
    /// The host's file system refused to say what is there.
    Io(io::ErrorKind),
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathError::NotAbsolute => write!(f, "the path is not absolute"),
            PathError::Traversal => write!(f, "the path holds `..`"),
            PathError::Unmapped => write!(f, "the path is outside the shared workspace"),
            PathError::Secrets => write!(f, "{SECRETS} is never shared"),
            PathError::Escapes => write!(f, "a symlink leads out of the shared workspace"),
            PathError::NotUtf8 => write!(f, "the path is not UTF-8"),
            PathError::Io(kind) => write!(f, "the path cannot be read: {kind}"),
        }
    }
}

impl std::error::Error for PathError {}

/// One host workspace and its mount in the guest.
#[derive(Clone, Debug)]
pub struct WorkspacePathMapper {
    /// The root as the caller named it, which paths may be written under.
    named: PathBuf,
    /// The root with its symlinks resolved.
    root: PathBuf,
}

impl WorkspacePathMapper {
    /// A mapper for the directory `host_root`.
    pub fn new(host_root: &Path) -> Result<Self, PathError> {
        check_lexical(host_root)?;
        let root = host_root.canonicalize().map_err(|err| PathError::Io(err.kind()))?;
        if root.starts_with(SECRETS) {
            return Err(PathError::Secrets);
        }
        if !root.is_dir() {
            return Err(PathError::Io(io::ErrorKind::NotADirectory));
        }
        Ok(Self { named: host_root.to_path_buf(), root })
    }

    /// The workspace, with its symlinks resolved.
    pub fn host_root(&self) -> &Path {
        &self.root
    }

    /// The guest path of `host_path`, which need not exist. Symlinks on the
    /// way are resolved, so the guest gets a path that works there.
    pub fn to_guest(&self, host_path: &Path) -> Result<String, PathError> {
        check_lexical(host_path)?;
        let inside = host_path
            .strip_prefix(&self.root)
            .or_else(|_| host_path.strip_prefix(&self.named))
            .map_err(|_| PathError::Unmapped)?;
        let resolved = self.resolve(inside)?;
        let mut guest = GUEST_ROOT.to_string();
        for part in resolved.strip_prefix(&self.root).map_err(|_| PathError::Escapes)?.components() {
            guest.push('/');
            guest.push_str(part.as_os_str().to_str().ok_or(PathError::NotUtf8)?);
        }
        Ok(guest)
    }

    /// The host path of `guest_path`, which need not exist.
    pub fn to_host(&self, guest_path: &str) -> Result<PathBuf, PathError> {
        let rest = guest_path.strip_prefix('/').ok_or(PathError::NotAbsolute)?;
        let mut parts = rest.split('/').filter(|part| !part.is_empty() && *part != ".").peekable();
        if parts.clone().any(|part| part == "..") {
            return Err(PathError::Traversal);
        }
        match parts.next() {
            Some(first) if first == &SECRETS[1..] => return Err(PathError::Secrets),
            Some(first) if first == &GUEST_ROOT[1..] => {}
            _ => return Err(PathError::Unmapped),
        }
        let mut inside = PathBuf::new();
        for part in parts {
            // One plain name to the host too (no separator, drive or NUL).
            let mut read = Path::new(part).components();
            match (read.next(), read.next()) {
                (Some(Component::Normal(name)), None) if name == part && !part.contains('\0') => inside.push(name),
                _ => return Err(PathError::Unmapped),
            }
        }
        self.resolve(&inside)
    }

    /// `root/inside` with the symlinks of its existing part resolved, refused
    /// when they leave the root.
    fn resolve(&self, inside: &Path) -> Result<PathBuf, PathError> {
        let full = self.root.join(inside);
        let mut existing = full.as_path();
        loop {
            match existing.symlink_metadata() {
                Ok(_) => break,
                Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
                Err(err) => return Err(PathError::Io(err.kind())),
            }
            existing = existing.parent().ok_or(PathError::Escapes)?;
        }
        // A dangling symlink could point anywhere once its target appears.
        let mut resolved = existing.canonicalize().map_err(|_| PathError::Escapes)?;
        if resolved.starts_with(SECRETS) {
            return Err(PathError::Secrets);
        }
        if !resolved.starts_with(&self.root) {
            return Err(PathError::Escapes);
        }
        for part in full.strip_prefix(existing).map_err(|_| PathError::Escapes)?.components() {
            resolved.push(part);
        }
        Ok(resolved)
    }
}

/// An absolute path without `..` that does not name `/secrets`.
fn check_lexical(path: &Path) -> Result<(), PathError> {
    if !path.is_absolute() {
        return Err(PathError::NotAbsolute);
    }
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(PathError::Traversal);
    }
    if path.starts_with(SECRETS) {
        return Err(PathError::Secrets);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn workspace_paths_translate_both_ways_and_nothing_else_does() {
        let scratch = std::env::temp_dir().join(format!("agent-vm-path-map-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        let ws = scratch.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(scratch.join("Documents")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "").unwrap();
        symlink("src", ws.join("alias")).unwrap();
        symlink(scratch.join("Documents"), ws.join("out")).unwrap();
        symlink(scratch.join("nothing-yet"), ws.join("dangling")).unwrap();
        symlink("/secrets", ws.join("keys")).unwrap();
        symlink(&ws, scratch.join("ws-link")).unwrap();

        let map = WorkspacePathMapper::new(&ws).unwrap();
        let root = map.host_root().to_path_buf();
        for (host, guest) in [
            ("", "/workspace"),
            ("src/lib.rs", "/workspace/src/lib.rs"),
            ("new/dir/file", "/workspace/new/dir/file"),
        ] {
            assert_eq!(map.to_guest(&ws.join(host)).as_deref(), Ok(guest));
            assert_eq!(map.to_host(guest), Ok(root.join(host)));
        }
        assert_eq!(map.to_guest(&ws.join("alias/lib.rs")).as_deref(), Ok("/workspace/src/lib.rs"));
        assert_eq!(map.to_host("/workspace//./alias/lib.rs"), Ok(root.join("src/lib.rs")));
        // A root named through a symlink translates under either name.
        let linked = WorkspacePathMapper::new(&scratch.join("ws-link")).unwrap();
        assert_eq!(linked.to_guest(&scratch.join("ws-link/src")).as_deref(), Ok("/workspace/src"));
        assert_eq!(linked.to_guest(&root.join("src")).as_deref(), Ok("/workspace/src"));

        for guest in ["/secrets", "/secrets/key", "//secrets"] {
            assert_eq!(map.to_host(guest), Err(PathError::Secrets), "{guest}");
        }
        assert_eq!(map.to_guest(Path::new("/secrets/key")), Err(PathError::Secrets));
        assert_eq!(WorkspacePathMapper::new(Path::new("/secrets")).map(drop), Err(PathError::Secrets));
        for guest in ["/workspace/../escape", "/workspace/src/..", "/../secrets"] {
            assert_eq!(map.to_host(guest), Err(PathError::Traversal), "{guest}");
        }
        assert_eq!(map.to_guest(&ws.join("src/../../Documents")), Err(PathError::Traversal));
        for guest in ["/", "/etc/passwd", "/workspaces/x", "/mnt/Documents"] {
            assert_eq!(map.to_host(guest), Err(PathError::Unmapped), "{guest}");
        }
        assert_eq!(map.to_host("workspace/src"), Err(PathError::NotAbsolute));
        assert_eq!(map.to_guest(&scratch.join("Documents/a")), Err(PathError::Unmapped));
        for name in ["out", "out/new", "dangling", "dangling/new"] {
            assert_eq!(map.to_guest(&ws.join(name)), Err(PathError::Escapes), "{name}");
            assert_eq!(map.to_host(&format!("/workspace/{name}")), Err(PathError::Escapes), "{name}");
        }
        assert!(map.to_host("/workspace/keys").is_err());
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
