//! Fuzz target for the picture-source policy: which picture paths in a peer's markdown may be
//! read from disk. Input: byte 0 picks the base dir (none, the root, a relative one, a deeper
//! absolute one) and, in its upper bits, the root (the base, or 1 to 3 levels above an absolute
//! base); the rest is the source text (lossy UTF-8). Seeds are built here; nothing is read from disk.
//!
//! Smoke only: this crate is on the widget stack, so no campaign runs it.
//!
//! Oracle, with the picture dirs the byte picks (none for no base or a relative one):
//! - P1. With no dirs, `default_image_source` never names a file.
//! - P2. A local default result is always `FileIn { path, root }` with `root == dirs.root()` and
//!   `path` absolute, strictly inside the root (one or more normal components), no network or
//!   device path, no `.` or `..` component; never `File`. (Links below the root are checked when
//!   the file is read, which this target does not do.)
//! - P3 (Unix). The absolute spelling of such a `path` and its `file://` URL give the same
//!   `FileIn` or `None`, never another file.
//! - P4. `Http` and `Data` results carry `src` unchanged; a scheme other than `file`, `data`,
//!   `http` and `https` gives `None`; a network path `src` gives no file.
//! - R1. With a resolver, `File(p)` only when it answered `File(q)` with `q` absolute, and `p` is
//!   `q` made lexical (no `.` or `..`), no device or network path; the dirs never change the
//!   result. A resolver's `FileIn { q, root }` gives `FileIn` with that root and a `path` strictly
//!   inside it, or `None`.
//! - R2. A resolver's `None` is `None`; the default policy is never consulted behind a resolver.

use makepad_fuzz::{Rng, Target};
use makepad_widgets_rich_text::markdown::{default_image_source, image_source, is_device_path, is_network_path, ImageResolver, ImageSource, PictureDirs};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

fn has_scheme(src: &str) -> Option<&str> {
    let (scheme, _) = src.split_once(':')?;
    (scheme.len() > 1 && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))).then_some(scheme)
}

/// What every local result obeys, whoever answered it.
fn check_local(src: &str, dirs: Option<&PictureDirs>, path: &Path, what: &str) {
    assert!(!is_network_path(src), "{what}: network path {src:?} became the file read {path:?}");
    assert!(path.is_absolute(), "{what}: {src:?} (dirs {dirs:?}) became the relative file {path:?}");
    assert!(!is_network_path(&path.to_string_lossy()), "{what}: {src:?} (dirs {dirs:?}) became the network file {path:?}");
    assert!(!is_device_path(path), "{what}: {src:?} (dirs {dirs:?}) became the device file {path:?}");
    assert!(
        !path.components().any(|part| matches!(part, Component::ParentDir | Component::CurDir)),
        "{what}: {src:?} (dirs {dirs:?}) became {path:?} with a . or .. component"
    );
}

/// `path` lies strictly inside `root`: one or more normal components below it.
fn strictly_inside(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rest| {
        rest.components().next().is_some() && rest.components().all(|part| matches!(part, Component::Normal(_)))
    })
}

/// P1, P2 and P4 for one default-policy answer.
fn check_default(src: &str, dirs: Option<&PictureDirs>, got: &Option<ImageSource>, what: &str) {
    match got {
        Some(ImageSource::File(path)) => panic!("{what}: {src:?} (dirs {dirs:?}) became the owner's file {path:?}"),
        Some(ImageSource::FileIn { path, root }) => {
            let dirs = dirs.unwrap_or_else(|| panic!("{what}: {src:?} named the file {path:?} with no dirs"));
            check_local(src, Some(dirs), path, what);
            assert_eq!(root, dirs.root(), "{what}: {src:?} (dirs {dirs:?}) answered the root {root:?}");
            assert!(strictly_inside(path, root), "{what}: {src:?} (dirs {dirs:?}) became {path:?} outside the root");
        }
        Some(ImageSource::Http(url)) | Some(ImageSource::Data(url)) => {
            assert_eq!(url, src, "{what}: {src:?} changed to {url:?}");
        }
        Some(ImageSource::Bytes { .. }) => {
            panic!("{what}: {src:?} (dirs {dirs:?}) became held bytes under the default policy");
        }
        None => {}
    }
    if let (Some(scheme), Some(_)) = (has_scheme(src), got) {
        assert!(["file", "data", "http", "https"].iter().any(|ok| scheme.eq_ignore_ascii_case(ok)),
            "{what}: the scheme of {src:?} is not one of ours");
    }
}

/// P3: the spelling of a result's path does not matter.
#[cfg(unix)]
fn check_spellings(dirs: Option<&PictureDirs>, got: &Option<ImageSource>) {
    let Some(ImageSource::FileIn { path, .. }) = got else { return };
    let Some(text) = path.to_str() else { return };
    let mut url = String::from("file://");
    for &byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/._-~".contains(&byte) {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    for spelling in [text.to_owned(), url] {
        match default_image_source(&spelling, dirs) {
            None => {}
            Some(again) => assert_eq!(&again, got.as_ref().unwrap(), "the spelling {spelling:?} named another file than {path:?}"),
        }
    }
}

/// R1 and R2 for a resolver answering `File(src)`, one answering `FileIn { src, root }`, and one
/// answering nothing.
fn check_resolvers(src: &str, dirs: Option<&PictureDirs>) {
    let echo: ImageResolver = Arc::new(|src: &str| Some(ImageSource::File(PathBuf::from(src))));
    let got = image_source(src, dirs, Some(&echo));
    assert_eq!(got, image_source(src, None, Some(&echo)), "the dirs changed a resolver's answer for {src:?}");
    match &got {
        Some(ImageSource::File(path)) => {
            check_local(src, dirs, path, "echo resolver");
            if !Path::new(src).components().any(|part| matches!(part, Component::ParentDir)) {
                assert_eq!(path, Path::new(src), "echo resolver: {src:?} moved to {path:?}");
            }
        }
        other => assert!(other.is_none(), "echo resolver: {src:?} became {other:?}"),
    }

    let fixed = platform_root().join("fixed");
    let in_fixed: ImageResolver = {
        let fixed = fixed.clone();
        Arc::new(move |src: &str| Some(ImageSource::FileIn { path: PathBuf::from(src), root: fixed.clone() }))
    };
    match image_source(src, dirs, Some(&in_fixed)) {
        Some(ImageSource::FileIn { path, root }) => {
            check_local(src, dirs, &path, "FileIn resolver");
            assert_eq!(root, fixed, "FileIn resolver: {src:?} changed the root to {root:?}");
            assert!(strictly_inside(&path, &root), "FileIn resolver: {src:?} became {path:?} outside {root:?}");
        }
        other => assert!(other.is_none(), "FileIn resolver: {src:?} became {other:?}"),
    }

    let nothing: ImageResolver = Arc::new(|_| None);
    assert_eq!(image_source(src, dirs, Some(&nothing)), None, "a resolver's None was overridden for {src:?}");
}

/// A platform's root folder, so the absolute bases below are absolute everywhere.
fn platform_root() -> PathBuf {
    PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" })
}

fn run(bytes: &[u8]) {
    let Some((&first, rest)) = bytes.split_first() else { return };
    let src = String::from_utf8_lossy(rest);
    let src: &str = &src;
    let base: Option<PathBuf> = match first % 4 {
        0 => None,
        1 => Some(platform_root()),
        2 => Some(PathBuf::from("docs/notes")),
        _ => Some(platform_root().join("ws/docs/notes")),
    };
    let root = base.as_deref().map(|base| {
        let mut root = base;
        for _ in 0..(first / 4) % 4 {
            if base.is_absolute() {
                root = root.parent().unwrap_or(root);
            }
        }
        root
    });
    let dirs = match (base.as_deref(), root) {
        (Some(base), Some(root)) => PictureDirs::in_root(base, root),
        _ => None,
    };
    let dirs = dirs.as_ref();
    let got = default_image_source(src, dirs);
    check_default(src, dirs, &got, "default_image_source");
    assert_eq!(image_source(src, dirs, None), got, "image_source without a resolver is the default policy for {src:?}");
    if dirs.is_none() {
        assert!(!matches!(got, Some(ImageSource::File(_) | ImageSource::FileIn { .. })), "no dirs, yet {src:?} named {got:?}");
    }
    #[cfg(unix)]
    check_spellings(dirs, &got);
    check_resolvers(src, dirs);
}

const FRAGMENTS: &[&str] = &[
    "\\\\", "//", "/", "\\", "\\\\?\\", "\\\\.\\", "//./", "//?/", "host", "share", "192.0.2.1", "file:", "file://", "file:///", "file://host/", "file://localhost/", "file:///dev/", "file:///proc/self/", "blob:", "data:", "data:image/png;base64,", "http://192.0.2.1/", "https://",
    "..", "../", "..\\", "./", ".", "/dev/", "/proc/", "/sys/", "/net/", "/Network/", "dev", "proc", "sys", "C:", "C:\\", "NUL", "COM1", "CON", "%2e%2e", "%2f", "%5c", "?", "#", "a.png", "pic (1).png", "é", " ", "\t", "\u{0}", "\u{202e}",
];

fn generate(rng: &mut Rng, out: &mut Vec<u8>) {
    out.push(rng.byte());
    let pieces = 1 + rng.below(10);
    for _ in 0..pieces {
        out.extend_from_slice(FRAGMENTS[rng.below(FRAGMENTS.len())].as_bytes());
    }
}

fn seeds(out: &mut Vec<Vec<u8>>) {
    for base in 0..16u8 {
        for src in [
            "", "a.png", "./a.png", "dir/../a.png", "../../../../dev/null", "../../../../proc/self/mem", "/dev/null", "/proc/self/environ", "/sys/kernel", "/Dev/null", "/NETWORK/x",
            "\\\\192.0.2.1\\share\\a.png", "//192.0.2.1/share/a.png", "\\/192.0.2.1/a.png", "/\\192.0.2.1\\a.png", "\\\\?\\C:\\a.png", "\\\\.\\pipe\\x", "//./dev/null", "C:\\a.png", "CON", "NUL.png",
            "file:///a.png", "file://192.0.2.1/share/a.png", "file://localhost/a.png", "file:///dev/null", "file:///../../dev/null", "file:////192.0.2.1/share", "file://\\\\192.0.2.1\\a", "FILE:///proc/self/mem",
            "blob:http://192.0.2.1/x", "data:image/png;base64,AAAA", "http://192.0.2.1/a.png", "https://192.0.2.1/a.png", "javascript:x", "%2e%2e/%2e%2e/dev/null",
        ] {
            out.push([&[base][..], src.as_bytes()].concat());
        }
    }
}

const DICT: &[&[u8]] = &[b"file://", b"file:///", b"\\\\", b"//", b"\\\\?\\", b"\\\\.\\", b"../", b"/dev/", b"/proc/", b"/sys/", b"blob:", b"data:", b"http://", b"https://"];

static IMAGE_POLICY: Target = Target { name: "image_policy", run, seeds, dict: DICT, generate: Some(generate), max_len: 256, smoke_execs: IMAGE_POLICY_EXECS, ..Target::BASE };
const IMAGE_POLICY_REGRESS: &[(&str, &[u8])] = &[
    // Base "/" and the source `\`: joined on Unix to `/\`, a network prefix, and once read as a file.
    ("a backslash under the root", b"\x01\\"),
];
/// A run is three path resolutions on a short string: the default count, to be checked against the time budget.
const IMAGE_POLICY_EXECS: u32 = 20000;

#[test]
fn fuzz_image_policy() {
    makepad_fuzz::run(&IMAGE_POLICY, IMAGE_POLICY_REGRESS)
}
