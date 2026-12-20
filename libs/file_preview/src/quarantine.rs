//! Download provenance. The `user.makepad.quarantine` attribute is read first.
//! Volumes without extended attributes keep the same JSON in a hidden sidecar,
//! `.makepad.quarantine/<file name>` beside the file. All calls do file I/O and
//! belong on a worker.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

/// The hidden directory holding the sidecars of the files beside it.
pub const SIDECAR_DIR: &str = ".makepad.quarantine";

// A sidecar is untrusted volume content. Longer ones read as unknown origin.
const SIDECAR_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Provenance {
    /// Scheme, host and port. Empty when unknown.
    pub origin: String,
    /// The download URL without user info, query or fragment.
    pub url: String,
    pub referrer: Option<String>,
    /// Download time in milliseconds since the epoch.
    pub timestamp_ms: Option<u64>,
}

impl Provenance {
    fn parse(bytes: &[u8]) -> Self {
        let Ok(json) = makepad_strict_json::parse(bytes) else {
            // A bare host, optionally NUL-terminated.
            let first = bytes.split(|&b| b == 0).next().unwrap_or_default();
            return Self { origin: redact(&String::from_utf8_lossy(first)), ..Self::default() };
        };
        let text = |key| json.get(key).and_then(|v| v.as_str()).map(redact).unwrap_or_default();
        Self {
            origin: text("origin"),
            url: text("url"),
            referrer: Some(text("referrer")).filter(|r| !r.is_empty()),
            timestamp_ms: json.get("ts").and_then(|v| v.as_u64()),
        }
    }

    pub fn host(&self) -> String {
        if self.url.starts_with("data:") {
            return "Inline data".into();
        }
        let rest = self.origin.split_once("://").map_or(self.origin.as_str(), |(_, rest)| rest);
        let authority = rest.split('/').next().unwrap_or_default();
        let end = match authority.strip_prefix('[') {
            Some(v6) => v6.find(']').map(|at| at + 2),
            None => authority.find(':'),
        };
        let host = &authority[..end.unwrap_or(authority.len())];
        if host.is_empty() { "Unknown origin".into() } else { host.into() }
    }
}

/// Stored values are redacted by the writer. Repeat it here, since the file
/// may come from anywhere.
fn redact(raw: &str) -> String {
    let text: String = raw.chars().filter(|c| !c.is_control()).collect();
    if text.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("data:")) {
        return "data:".into();
    }
    let text = text.split(['?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = text.split_once("://") else { return text.into() };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host}{path}")
}

/// Where the sidecar of `path` lives, whether or not one exists.
pub fn sidecar_path(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?;
    Some(path.with_file_name(SIDECAR_DIR).join(name))
}

// Neither the directory nor the sidecar may redirect through a link.
fn existing_sidecar(path: &Path) -> Option<PathBuf> {
    let sidecar = sidecar_path(path)?;
    let is = |p: &Path, dir: bool| fs::symlink_metadata(p).is_ok_and(|m| if dir { m.is_dir() } else { m.is_file() });
    (is(sidecar.parent()?, true) && is(&sidecar, false)).then_some(sidecar)
}

/// The provenance of `path`, or `None` when it carries no mark.
pub fn read(path: &Path) -> Option<Provenance> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(bytes) = xattr::read(path) {
        return Some(Provenance::parse(&bytes));
    }
    let sidecar = existing_sidecar(path)?;
    let mut bytes = Vec::new();
    let read = fs::File::open(sidecar).and_then(|file| file.take(SIDECAR_BYTES).read_to_end(&mut bytes));
    Some(match read {
        Ok(_) => Provenance::parse(&bytes),
        Err(_) => Provenance::default(),
    })
}

/// Remove both forms of the mark.
pub fn clear(path: &Path) -> io::Result<()> {
    let sidecar = existing_sidecar(path).is_some();
    remove_sidecar(path)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match xattr::remove(path) {
        Ok(()) => return Ok(()),
        Err(error) if !sidecar => return Err(error),
        Err(_) => {}
    }
    if sidecar { Ok(()) } else { Err(io::Error::new(io::ErrorKind::NotFound, "No quarantine mark")) }
}

/// Call after deleting `path`. A missing sidecar is not an error.
pub fn remove_sidecar(path: &Path) -> io::Result<()> {
    match existing_sidecar(path) {
        Some(sidecar) => fs::remove_file(sidecar),
        None => Ok(()),
    }
}

/// Call after renaming `from` to `to`, which must have been unoccupied. The
/// sidecar follows the file, and a leftover one at `to` never attaches to it.
pub fn move_sidecar(from: &Path, to: &Path) -> io::Result<()> {
    if from == to {
        return Ok(());
    }
    let Some(source) = existing_sidecar(from) else { return remove_sidecar(to) };
    let (Some(target), Some(directory)) = (sidecar_path(to), to.parent().map(|p| p.join(SIDECAR_DIR))) else {
        return Err(io::Error::other("Missing destination name"));
    };
    match fs::create_dir(&directory) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ if !fs::symlink_metadata(&directory)?.is_dir() => {
            return Err(io::Error::other("Download provenance directory is blocked"));
        }
        _ => {}
    }
    fs::rename(source, target)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(unsafe_code)]
mod xattr {
    use std::{
        ffi::{c_char, c_int, c_void, CString},
        io, os::unix::ffi::OsStrExt, path::Path,
    };

    // Only the app's origin attribute. Native system security labels are
    // managed independently by the operating system.
    const NAME: &std::ffi::CStr = c"user.makepad.quarantine";
    #[cfg(target_os = "macos")]
    const NOFOLLOW: c_int = 1;

    #[cfg(target_os = "linux")]
    #[allow(unsafe_code)] // The calls below state their invariants.
    unsafe extern "C" {
        #[cfg_attr(not(makepad_os), link_name = "lgetxattr")]
        fn getxattr(path: *const c_char, name: *const c_char, data: *mut c_void, len: usize) -> isize;
        #[cfg_attr(not(makepad_os), link_name = "lremovexattr")]
        fn removexattr(path: *const c_char, name: *const c_char) -> c_int;
        #[cfg(test)]
        #[cfg_attr(not(makepad_os), link_name = "lsetxattr")]
        fn setxattr(path: *const c_char, name: *const c_char, data: *const c_void, len: usize, flags: c_int) -> c_int;
    }

    #[cfg(target_os = "macos")]
    #[allow(unsafe_code)] // The calls below state their invariants.
    unsafe extern "C" {
        fn getxattr(path: *const c_char, name: *const c_char, data: *mut c_void, len: usize, pos: u32, options: c_int) -> isize;
        fn removexattr(path: *const c_char, name: *const c_char, options: c_int) -> c_int;
        #[cfg(test)]
        fn setxattr(path: *const c_char, name: *const c_char, data: *const c_void, len: usize, pos: u32, options: c_int) -> c_int;
    }

    pub(super) fn read(path: &Path) -> Option<Vec<u8>> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let read = |data: &mut [u8]| {
            let out = if data.is_empty() { std::ptr::null_mut() } else { data.as_mut_ptr().cast() };
            // SAFETY: both strings are terminated, the output points to
            // data.len() writable bytes. A zero length asks for the size.
            #[cfg(target_os = "linux")]
            let n = unsafe { getxattr(path.as_ptr(), NAME.as_ptr(), out, data.len()) };
            #[cfg(target_os = "macos")]
            let n = unsafe { getxattr(path.as_ptr(), NAME.as_ptr(), out, data.len(), 0, NOFOLLOW) };
            usize::try_from(n).ok()
        };
        let mut data = vec![0; read(&mut [])?];
        let count = read(&mut data)?;
        data.truncate(count);
        Some(data)
    }

    pub(super) fn remove(path: &Path) -> io::Result<()> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: both C strings live through the synchronous call. The
        // host operations do not follow the final symbolic link.
        #[cfg(target_os = "linux")]
        let result = unsafe { removexattr(path.as_ptr(), NAME.as_ptr()) };
        #[cfg(target_os = "macos")]
        let result = unsafe { removexattr(path.as_ptr(), NAME.as_ptr(), NOFOLLOW) };
        if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// False when the volume has no extended attributes.
    #[cfg(test)]
    pub(super) fn set(path: &Path, bytes: &[u8]) -> bool {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the C strings are terminated and bytes is readable for its
        // full length through this synchronous call.
        #[cfg(target_os = "linux")]
        let rc = unsafe { setxattr(path.as_ptr(), NAME.as_ptr(), bytes.as_ptr().cast(), bytes.len(), 0) };
        #[cfg(target_os = "macos")]
        let rc = unsafe { setxattr(path.as_ptr(), NAME.as_ptr(), bytes.as_ptr().cast(), bytes.len(), 0, NOFOLLOW) };
        rc == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The bytes the browser's download stamp writes.
    const JSON: &[u8] = br#"{"origin":"https://files.test:8443","url":"https://files.test:8443/file.pdf","referrer":"https://a.test","ts":123}"#;

    #[test]
    fn attribute_wins_and_the_sidecar_covers_volumes_without_it() {
        let dir = std::env::temp_dir().join(format!("preview-quarantine-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("file.pdf");
        fs::write(&file, b"file").unwrap();
        assert_eq!(read(&file), None);
        assert_eq!(Provenance::parse(b"").host(), "Unknown origin");

        fs::create_dir(dir.join(".makepad.quarantine")).unwrap();
        fs::write(dir.join(".makepad.quarantine/file.pdf"), JSON).unwrap();
        let mark = read(&file).unwrap();
        assert_eq!(mark, Provenance {
            origin: "https://files.test:8443".into(),
            url: "https://files.test:8443/file.pdf".into(),
            referrer: Some("https://a.test".into()),
            timestamp_ms: Some(123),
        });
        assert_eq!(mark.host(), "files.test");

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if xattr::set(&file, br#"{"origin":"https://[::1]:80","url":"https://id:secret@[::1]:80/a?secret#secret","referrer":null,"ts":5}"#) {
            let mark = read(&file).unwrap();
            assert_eq!((mark.url.as_str(), mark.host().as_str(), mark.referrer.as_deref()), ("https://[::1]:80/a", "[::1]", None));
            assert!(xattr::set(&file, b"example.com\0other"));
            assert_eq!(read(&file).unwrap().host(), "example.com");
        }

        let moved = dir.join("moved.pdf");
        fs::rename(&file, &moved).unwrap();
        move_sidecar(&file, &moved).unwrap();
        assert!(!sidecar_path(&file).unwrap().exists());
        assert_eq!(fs::read(sidecar_path(&moved).unwrap()).unwrap(), JSON);
        clear(&moved).unwrap();
        assert_eq!(read(&moved), None);

        // A leftover sidecar never attaches to an unmarked arrival.
        fs::write(sidecar_path(&file).unwrap(), JSON).unwrap();
        fs::rename(&moved, &file).unwrap();
        move_sidecar(&moved, &file).unwrap();
        assert_eq!(read(&file), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
