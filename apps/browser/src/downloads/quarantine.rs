//! Browser download provenance. Files reads the origin from this attribute, and
//! MakepadOS sets its VFS quarantine flag when the attribute is installed. On macOS
//! the file also gets the system's own quarantine attribute, so Gatekeeper checks it.
//! Windows receives a Mark of the Web on the same staged file.
use makepad_strict_json::{obj, s, Value};
use makepad_web_net::{Origin, Url};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

fn web_url(raw: &str) -> Option<Url> {
    // Avoid parsing an entire inline file just to determine its origin.
    let scheme = raw.split_once(':')?.0;
    if !["http", "https", "blob"].iter().any(|s| scheme.eq_ignore_ascii_case(s)) {
        return None;
    }
    Url::parse(raw.split(['?', '#']).next()?).ok()
}

fn origin(raw: &str) -> Option<Origin> {
    match web_url(raw)?.origin() {
        Origin::Opaque(_) => None,
        tuple => Some(tuple),
    }
}

/// Safe for download history. Drop userinfo, query, fragment and blob tokens.
pub fn redacted(raw: &str) -> String {
    match web_url(raw) {
        Some(url) if url.scheme() == "blob" => format!("blob:{}", url.origin()),
        Some(url) => format!("{}{}", url.origin(), url.path()),
        None if raw.split_once(':').is_some_and(|(s, _)| s.eq_ignore_ascii_case("data")) => "data:".into(),
        None => String::new(),
    }
}

pub fn host(raw: &str) -> String {
    match origin(raw) {
        Some(Origin::Tuple { host, .. }) => host.into(),
        _ if raw.starts_with("data:") => "Inline data".into(),
        _ => "Unknown origin".into(),
    }
}

/// A pending sidecar belongs to this publication until the data rename succeeds.
#[must_use]
pub struct Stamp(Option<PathBuf>);

impl Stamp {
    pub fn commit(mut self) {
        self.0 = None;
    }
}

impl Drop for Stamp {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            if let Err(error) = fs::remove_file(path) {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("browser: could not remove download provenance: {error}");
                }
            }
        }
    }
}

fn sidecar(destination: &Path, bytes: &[u8]) -> io::Result<Stamp> {
    // A separate hidden directory allows a full-length filename on this volume.
    let name = destination.file_name().ok_or_else(|| io::Error::other("Missing download name"))?;
    let directory = destination.with_file_name(".makepad.quarantine");
    match fs::create_dir(&directory) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(&directory)?.is_dir() {
                return Err(io::Error::other("Download provenance directory is blocked"));
            }
        }
        Err(e) => return Err(e),
    }
    let path = directory.join(name);
    let mut file = fs::File::create_new(&path)?;
    let stamp = Stamp(Some(path));
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    result.map(|_| stamp)
}

/// The value of macOS's `com.apple.quarantine`: `flags;time;agent;event`, the time in
/// hexadecimal Unix seconds. The flags say a web download the person has not opened yet.
#[cfg(any(target_os = "macos", test))]
fn apple_quarantine(now_ms: u64, random: [u8; 16]) -> String {
    let mut id = random;
    // RFC 9562 version 4 and variant bits.
    (id[6], id[8]) = (id[6] & 0x0f | 0x40, id[8] & 0x3f | 0x80);
    let hex: String = id.iter().map(|b| format!("{b:02X}")).collect();
    format!("0081;{:08x};Makepad Browser;{}-{}-{}-{}-{}", now_ms / 1000, &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

/// Whether the volume has no extended attributes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unsupported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported || (cfg!(target_os = "macos") && error.raw_os_error() == Some(45))
}

/// Internet zone. Never interpolate response-controlled text into the INI stream.
pub fn mark_of_the_web() -> &'static [u8] {
    b"[ZoneTransfer]\r\nZoneId=3\r\n"
}

#[test]
fn windows_zone_stream_has_only_the_internet_zone() {
    assert_eq!(mark_of_the_web(), b"[ZoneTransfer]\r\nZoneId=3\r\n");
}

/// Stamp the staged file before renaming it to the reserved destination.
pub fn stamp(part: &Path, destination: &Path, url: &str, referrer: Option<&str>, now_ms: u64) -> io::Result<Stamp> {
    let json = obj(vec![
        ("origin", s(origin(url).map(|o| o.to_string()).unwrap_or_default())),
        ("url", s(redacted(url))),
        ("referrer", referrer.and_then(origin).map_or(Value::Null, |o| s(o.to_string()))),
        ("ts", Value::Int(i64::try_from(now_ms).map_err(io::Error::other)?)),
    ]).to_json();
    #[cfg(target_os = "macos")]
    {
        let mut random = [0; 16];
        makepad_widgets::makepad_platform::makepad_network::os_random(&mut random)?;
        // The system may have marked the new file already: this value takes its place.
        match xattr::set(part, xattr::APPLE, apple_quarantine(now_ms, random).as_bytes(), 0) {
            Err(e) if !unsupported(&e) => return Err(e),
            _ => {}
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match xattr::set(part, xattr::NAME, json.as_bytes(), xattr::CREATE) {
        Ok(()) => return Ok(Stamp(None)),
        Err(e) if unsupported(&e) => {}
        // Only a collision on the destination sidecar can be retried under a new name.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(io::Error::other(e)),
        Err(e) => return Err(e),
    }
    #[cfg(windows)]
    {
        // The alternate data stream follows its file across the publication rename.
        // Fail closed on volumes which cannot record the Internet zone.
        let mut stream = part.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let mut zone = fs::File::create(stream)?;
        zone.write_all(mark_of_the_web())?;
        zone.sync_all()?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let _ = part;
    sidecar(destination, json.as_bytes())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod xattr {
    use std::{
        ffi::{c_char, c_int, c_void, CStr, CString},
        io, os::unix::ffi::OsStrExt, path::Path,
    };

    pub(super) const NAME: &CStr = c"user.makepad.quarantine";
    #[cfg(target_os = "macos")]
    pub(super) const APPLE: &CStr = c"com.apple.quarantine";
    #[cfg(target_os = "linux")]
    pub(super) const CREATE: c_int = 1;
    #[cfg(target_os = "macos")]
    const NOFOLLOW: c_int = 1;
    #[cfg(target_os = "macos")]
    pub(super) const CREATE: c_int = 2;

    #[cfg(target_os = "linux")]
    unsafe extern "C" {
        #[cfg_attr(not(makepad_os), link_name = "lsetxattr")]
        fn setxattr(path: *const c_char, name: *const c_char, value: *const c_void, len: usize, flags: c_int) -> c_int;
        #[cfg(test)]
        #[cfg_attr(not(makepad_os), link_name = "lgetxattr")]
        fn getxattr(path: *const c_char, name: *const c_char, value: *mut c_void, len: usize) -> isize;
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn setxattr(path: *const c_char, name: *const c_char, value: *const c_void, len: usize, pos: u32, flags: c_int) -> c_int;
        #[cfg(test)]
        fn getxattr(path: *const c_char, name: *const c_char, value: *mut c_void, len: usize, pos: u32, flags: c_int) -> isize;
    }

    /// `flags`: [`CREATE`] refuses to replace a value, 0 replaces it.
    pub(super) fn set(path: &Path, name: &CStr, bytes: &[u8], flags: c_int) -> io::Result<()> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: both C strings are terminated and bytes is readable for the
        // full length through this synchronous call.
        #[cfg(target_os = "linux")]
        let rc = unsafe { setxattr(path.as_ptr(), name.as_ptr(), bytes.as_ptr().cast(), bytes.len(), flags) };
        #[cfg(target_os = "macos")]
        let rc = unsafe { setxattr(path.as_ptr(), name.as_ptr(), bytes.as_ptr().cast(), bytes.len(), 0, NOFOLLOW | flags) };
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    #[cfg(test)]
    pub(super) fn read(path: &Path, name: &CStr) -> Vec<u8> {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut bytes = vec![0u8; 512];
        // SAFETY: the C strings are terminated and the output buffer remains
        // writable for its entire supplied length through this call.
        #[cfg(target_os = "linux")]
        let n = unsafe { getxattr(path.as_ptr(), name.as_ptr(), bytes.as_mut_ptr().cast(), bytes.len()) };
        #[cfg(target_os = "macos")]
        let n = unsafe { getxattr(path.as_ptr(), name.as_ptr(), bytes.as_mut_ptr().cast(), bytes.len(), 0, NOFOLLOW) };
        assert!(n > 0, "{}", io::Error::last_os_error());
        bytes.truncate(n as usize);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_quarantine_value_has_flags_hex_time_agent_and_uuid() {
        let value = apple_quarantine(1_700_000_000_999, [0xff; 16]);
        assert_eq!(value, "0081;6553f100;Makepad Browser;FFFFFFFF-FFFF-4FFF-BFFF-FFFFFFFFFFFF");
        assert!(apple_quarantine(0, [0; 16]).starts_with("0081;00000000;Makepad Browser;00000000-0000-4000-8000-"));
        #[cfg(target_os = "macos")]
        assert_eq!((xattr::APPLE, xattr::NAME), (c"com.apple.quarantine", c"user.makepad.quarantine"));
    }

    #[test]
    fn download_provenance_survives_publication_without_secrets() {
        let dir = std::env::temp_dir().join(format!("browser-provenance-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let part = dir.join(".dl-1.part");
        let dest = dir.join("file.pdf");
        fs::write(&part, b"file").unwrap();
        let url = "https://id:secret@files.test:8443/file.pdf?secret#secret";
        let meta = stamp(&part, &dest, url, Some("https://a.test/secret?secret#secret"), 123).unwrap();
        let sidecar_path = meta.0.clone();
        fs::rename(&part, &dest).unwrap();
        meta.commit();
        let bytes = match sidecar_path {
            Some(path) => fs::read(path).unwrap(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            None => xattr::read(&dest, xattr::NAME),
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            None => panic!("missing sidecar"),
        };
        let json = makepad_strict_json::parse(&bytes).unwrap();
        assert_eq!(json.get("origin").unwrap().as_str(), Some("https://files.test:8443"));
        assert_eq!(json.get("url").unwrap().as_str(), Some("https://files.test:8443/file.pdf"));
        assert_eq!(json.get("referrer").unwrap().as_str(), Some("https://a.test"));
        assert_eq!(json.get("ts").unwrap().as_u64(), Some(123));
        assert!(!json.to_json().contains("secret"));
        #[cfg(target_os = "macos")]
        {
            let mark = String::from_utf8(xattr::read(&dest, xattr::APPLE)).unwrap();
            assert!(mark.starts_with("0081;00000000;Makepad Browser;") && !mark.contains("secret"), "{mark}");
        }
        assert_eq!(host(url), "files.test");
        assert_eq!(redacted("data:,secret"), "data:");
        assert_eq!(redacted("blob:https://files.test/secret#id"), "blob:https://files.test");
        let other = dir.join("other.pdf");
        let pending = sidecar(&other, &bytes).unwrap();
        let path = pending.0.clone().unwrap();
        assert!(sidecar(&other, b"wrong").is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        drop(pending);
        assert!(!path.exists());
        let blocked = dir.join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join(".makepad.quarantine"), b"keep").unwrap();
        let error = sidecar(&blocked.join("file.pdf"), &bytes).err().unwrap();
        assert_ne!(error.kind(), io::ErrorKind::AlreadyExists);
        fs::remove_dir_all(dir).unwrap();
    }
}
