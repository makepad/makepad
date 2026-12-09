//! Path policy and no-follow opens shared by both reviewed-diff sources.
#[path = "cow_workspace_unicode.rs"]
mod unicode;

use super::*;
use std::ffi::OsStr;
use std::fs::{Metadata, OpenOptions};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyRisk {
    Standard,
    ExecutesOnHost,
}

pub fn classify_apply_risk(path: &Path, mode: Option<u32>) -> ApplyRisk {
    classify_leaf_risk(path, mode.unwrap_or(0), LeafKind::File)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LeafKind { File, Directory, Symlink }

pub(super) fn classify_leaf_risk(path: &Path, mode: u32, kind: LeafKind) -> ApplyRisk {
    // Directory execute bits grant traversal. Sharing write access or
    // changing the workspace root itself still requires separate approval.
    let executable = kind == LeafKind::File && mode & 0o111 != 0;
    if kind == LeafKind::Symlink || path.as_os_str().is_empty() || executable || mode & 0o022 != 0 {
        return ApplyRisk::ExecutesOnHost;
    }
    let parts: Vec<_> = path.iter().map(|name| fold(&name.to_string_lossy())).collect();
    let name = parts.last().map(String::as_str).unwrap_or_default();
    if parts.iter().any(|p| matches!(p.as_str(), ".github" | ".husky" | ".cargo" | ".claude" | ".codex"
        | ".gemini" | ".cursor" | ".vscode" | ".githooks"))
        || matches!(name, "build.rs" | "cargo.toml" | "rust-toolchain" | "rust-toolchain.toml" | "agents.md"
            | "claude.md" | "makefile" | "gnumakefile" | "cmakelists.txt" | "justfile" | "rakefile"
            | ".envrc" | ".pre-commit-config.yaml" | ".mcp.json" | "package.json" | "package.swift"
            | "pyproject.toml" | "flake.nix" | "shell.nix" | "mise.toml" | "build.gradle")
        || name.starts_with("build.gradle.")
        || name.rsplit_once('.').is_some_and(|(_, ext)| matches!(ext,
            "sh" | "bash" | "zsh" | "fish" | "py" | "pl" | "rb" | "ps1" | "bat" | "cmd"))
    {
        ApplyRisk::ExecutesOnHost
    } else {
        ApplyRisk::Standard
    }
}

fn fold(name: &str) -> String {
    if name.is_ascii() { return name.trim_end_matches(['.', ' ']).to_ascii_lowercase(); }
    let mut folded = String::new();
    for c in name.chars() {
        let c = match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap(),
            'İ' | 'ı' => 'i',
            c if ignored(c) => continue,
            c => c,
        };
        // Include multi-letter folds such as sharp S and final sigma.
        unicode::for_each_base(c, |base| {
            for c in base.to_uppercase().flat_map(char::to_lowercase) {
                if c == 'ß' {
                    folded.push_str("ss");
                } else if !ignored(c) {
                    folded.push(c);
                }
            }
        });
    }
    folded.truncate(folded.trim_end_matches(['.', ' ']).len());
    folded
}

pub(super) fn path_key(path: &Path, excludes: &[String], root_mode: bool) -> Result<Vec<String>, String> {
    if path.as_os_str().is_empty() && !root_mode { return Err("empty path".into()); }
    let mut parts = Vec::new();
    for part in path.components() {
        let Component::Normal(name) = part else { return Err("the path leaves the workspace".into()) };
        let name = name.to_str().ok_or("non-UTF-8 path component")?;
        let key = fold(name);
        if key.is_empty() || key.contains(['/', '\\']) || name.chars().any(char::is_control) {
            return Err("invalid path component".into());
        }
        #[cfg(windows)]
        if key.contains(':') || matches!(key.split('.').next(), Some("con" | "prn" | "aux" | "nul"))
            || key.starts_with("com") && key.as_bytes().get(3).is_some_and(u8::is_ascii_digit)
            || key.starts_with("lpt") && key.as_bytes().get(3).is_some_and(u8::is_ascii_digit) {
            return Err("invalid Windows path component".into());
        }
        if key == ".git" { return Err("changes to .git are forbidden".into()); }
        if excludes.iter().any(|ex| fold(ex) == key) { return Err("the path is in an excluded directory".into()); }
        parts.push(key);
    }
    Ok(parts)
}

pub(super) fn mode_of(meta: &Metadata) -> Option<u32> {
    #[cfg(all(unix, not(makepad_os)))]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o7777)
    }
    #[cfg(any(not(unix), makepad_os))]
    { let _ = meta; None }
}

#[cfg(unix)]
fn nofollow_flags() -> io::Result<i32> {
    #[cfg(any(target_vendor = "apple", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
    return Ok(0x100 | 0x4);
    #[cfg(all(any(target_os = "linux", target_os = "android"),
        any(target_arch = "arm", target_arch = "aarch64", target_arch = "powerpc", target_arch = "powerpc64")))]
    return Ok(0o100000 | 0o4000);
    #[cfg(all(any(target_os = "linux", target_os = "android"),
        any(target_arch = "x86", target_arch = "x86_64", target_arch = "riscv64", target_arch = "loongarch64", target_arch = "s390x")))]
    return Ok(0o400000 | 0o4000);
    #[allow(unreachable_code)]
    Err(io::Error::new(io::ErrorKind::Unsupported, "no no-follow flags defined on this host"))
}

fn open(path: &Path, directory: bool) -> io::Result<File> {
    let valid = |m: &Metadata| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if m.file_attributes() & 0x400 != 0 { return false; } // FILE_ATTRIBUTE_REPARSE_POINT
        }
        if directory { m.is_dir() } else { m.is_file() }
    };
    let invalid = || io::Error::new(io::ErrorKind::InvalidData,
        if directory { "not a real directory" } else { "not a regular file" });
    if !valid(&fs::symlink_metadata(path)?) { return Err(invalid()); }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nofollow_flags()?);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000 | if directory { 0x0200_0000 } else { 0 });
        if directory { options.share_mode(1 | 2); }
    }
    let file = options.open(path)?;
    if !valid(&file.metadata()?) { return Err(invalid()); }
    Ok(file)
}

/// Opens a regular file without following its final component or blocking on a FIFO.
pub fn open_regular_nofollow(path: &Path) -> io::Result<File> { open(path, false) }

/// A parent held for the lifetime of an operation. On Linux and Darwin all
/// child lookups and renames are relative to the opened directory's identity.
#[derive(Debug)]
pub(crate) struct Directory {
    handle: File,
    pub path: PathBuf,
}

impl Directory {
    /// Reopen a selected root one component at a time, without resolving a
    /// substituted ancestor symlink during a later review or apply.
    pub fn pin(path: &Path) -> io::Result<Self> {
        let abs = std::path::absolute(path)?;
        let base = abs.ancestors().last().ok_or_else(|| io::Error::other("no workspace root"))?;
        let rel = abs.strip_prefix(base).map_err(io::Error::other)?;
        if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(io::Error::other("invalid workspace root component"));
        }
        if rel.iter().any(|name| fold(&name.to_string_lossy()) == ".git") {
            return Err(io::Error::other("a workspace under .git cannot be applied"));
        }
        Self::open(base)?.walk(rel, false)
    }

    pub fn verify_location(&self, path: &Path) -> io::Result<()> {
        let now = Self::pin(path)?;
        if !same_object(&self.handle.metadata()?, &now.handle.metadata()?) {
            return Err(io::Error::other("the selected directory was replaced"));
        }
        Ok(())
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let handle = open(path, true)?;
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        let at = {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()))
        };
        #[cfg(target_os = "macos")]
        let at = {
            use std::os::unix::fs::MetadataExt;
            let meta = handle.metadata()?;
            PathBuf::from(format!("/.vol/{}/{}", meta.dev(), meta.ino()))
        };
        #[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "macos")))]
        let at = path.to_owned();
        Ok(Self { handle, path: at })
    }

    pub fn child(&self, name: &OsStr) -> io::Result<Self> { Self::open(&self.path.join(name)) }

    pub fn walk(&self, rel: &Path, create: bool) -> io::Result<Self> {
        let mut dir = Self { path: self.path.clone(), handle: self.handle.try_clone()? };
        for part in rel.iter() {
            dir = match dir.child(part) {
                Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                    let child = dir.path.join(part);
                    match fs::create_dir(&child) {
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                        other => other?,
                    }
                    dir.child(part)?
                }
                other => other?,
            };
        }
        Ok(dir)
    }

    pub fn file(&self) -> &File { &self.handle }
}

pub(super) fn same_object(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.file_type() == b.file_type() && a.created().is_ok_and(|t| b.created().ok() == Some(t))
    }
}

// General categories M (marks) and Cf (format controls), taken from the
// repository's Unicode 17 tables in libs/unicode/unicode-properties.
fn ignored(c: char) -> bool {
    const RANGES: &[(u32, u32)] = &[
        (0xad, 0xad), (0x300, 0x36f), (0x483, 0x489), (0x591, 0x5bd), (0x5bf, 0x5bf),
        (0x5c1, 0x5c2), (0x5c4, 0x5c5), (0x5c7, 0x5c7), (0x600, 0x605), (0x610, 0x61a),
        (0x61c, 0x61c), (0x64b, 0x65f), (0x670, 0x670), (0x6d6, 0x6dd), (0x6df, 0x6e4),
        (0x6e7, 0x6e8), (0x6ea, 0x6ed), (0x70f, 0x70f), (0x711, 0x711), (0x730, 0x74a),
        (0x7a6, 0x7b0), (0x7eb, 0x7f3), (0x7fd, 0x7fd), (0x816, 0x819), (0x81b, 0x823),
        (0x825, 0x827), (0x829, 0x82d), (0x859, 0x85b), (0x890, 0x891), (0x897, 0x89f),
        (0x8ca, 0x903), (0x93a, 0x93c), (0x93e, 0x94f), (0x951, 0x957), (0x962, 0x963),
        (0x981, 0x983), (0x9bc, 0x9bc), (0x9be, 0x9c4), (0x9c7, 0x9c8), (0x9cb, 0x9cd),
        (0x9d7, 0x9d7), (0x9e2, 0x9e3), (0x9fe, 0x9fe), (0xa01, 0xa03), (0xa3c, 0xa3c),
        (0xa3e, 0xa42), (0xa47, 0xa48), (0xa4b, 0xa4d), (0xa51, 0xa51), (0xa70, 0xa71),
        (0xa75, 0xa75), (0xa81, 0xa83), (0xabc, 0xabc), (0xabe, 0xac5), (0xac7, 0xac9),
        (0xacb, 0xacd), (0xae2, 0xae3), (0xafa, 0xaff), (0xb01, 0xb03), (0xb3c, 0xb3c),
        (0xb3e, 0xb44), (0xb47, 0xb48), (0xb4b, 0xb4d), (0xb55, 0xb57), (0xb62, 0xb63),
        (0xb82, 0xb82), (0xbbe, 0xbc2), (0xbc6, 0xbc8), (0xbca, 0xbcd), (0xbd7, 0xbd7),
        (0xc00, 0xc04), (0xc3c, 0xc3c), (0xc3e, 0xc44), (0xc46, 0xc48), (0xc4a, 0xc4d),
        (0xc55, 0xc56), (0xc62, 0xc63), (0xc81, 0xc83), (0xcbc, 0xcbc), (0xcbe, 0xcc4),
        (0xcc6, 0xcc8), (0xcca, 0xccd), (0xcd5, 0xcd6), (0xce2, 0xce3), (0xcf3, 0xcf3),
        (0xd00, 0xd03), (0xd3b, 0xd3c), (0xd3e, 0xd44), (0xd46, 0xd48), (0xd4a, 0xd4d),
        (0xd57, 0xd57), (0xd62, 0xd63), (0xd81, 0xd83), (0xdca, 0xdca), (0xdcf, 0xdd4),
        (0xdd6, 0xdd6), (0xdd8, 0xddf), (0xdf2, 0xdf3), (0xe31, 0xe31), (0xe34, 0xe3a),
        (0xe47, 0xe4e), (0xeb1, 0xeb1), (0xeb4, 0xebc), (0xec8, 0xece), (0xf18, 0xf19),
        (0xf35, 0xf35), (0xf37, 0xf37), (0xf39, 0xf39), (0xf3e, 0xf3f), (0xf71, 0xf84),
        (0xf86, 0xf87), (0xf8d, 0xf97), (0xf99, 0xfbc), (0xfc6, 0xfc6), (0x102b, 0x103e),
        (0x1056, 0x1059), (0x105e, 0x1060), (0x1062, 0x1064), (0x1067, 0x106d), (0x1071, 0x1074),
        (0x1082, 0x108d), (0x108f, 0x108f), (0x109a, 0x109d), (0x135d, 0x135f), (0x1712, 0x1715),
        (0x1732, 0x1734), (0x1752, 0x1753), (0x1772, 0x1773), (0x17b4, 0x17d3), (0x17dd, 0x17dd),
        (0x180b, 0x180f), (0x1885, 0x1886), (0x18a9, 0x18a9), (0x1920, 0x192b), (0x1930, 0x193b),
        (0x1a17, 0x1a1b), (0x1a55, 0x1a5e), (0x1a60, 0x1a7c), (0x1a7f, 0x1a7f), (0x1ab0, 0x1add),
        (0x1ae0, 0x1aeb), (0x1b00, 0x1b04), (0x1b34, 0x1b44), (0x1b6b, 0x1b73), (0x1b80, 0x1b82),
        (0x1ba1, 0x1bad), (0x1be6, 0x1bf3), (0x1c24, 0x1c37), (0x1cd0, 0x1cd2), (0x1cd4, 0x1ce8),
        (0x1ced, 0x1ced), (0x1cf4, 0x1cf4), (0x1cf7, 0x1cf9), (0x1dc0, 0x1dff), (0x200b, 0x200f),
        (0x202a, 0x202e), (0x2060, 0x2064), (0x2066, 0x206f), (0x20d0, 0x20f0), (0x2cef, 0x2cf1),
        (0x2d7f, 0x2d7f), (0x2de0, 0x2dff), (0x302a, 0x302f), (0x3099, 0x309a), (0xa66f, 0xa672),
        (0xa674, 0xa67d), (0xa69e, 0xa69f), (0xa6f0, 0xa6f1), (0xa802, 0xa802), (0xa806, 0xa806),
        (0xa80b, 0xa80b), (0xa823, 0xa827), (0xa82c, 0xa82c), (0xa880, 0xa881), (0xa8b4, 0xa8c5),
        (0xa8e0, 0xa8f1), (0xa8ff, 0xa8ff), (0xa926, 0xa92d), (0xa947, 0xa953), (0xa980, 0xa983),
        (0xa9b3, 0xa9c0), (0xa9e5, 0xa9e5), (0xaa29, 0xaa36), (0xaa43, 0xaa43), (0xaa4c, 0xaa4d),
        (0xaa7b, 0xaa7d), (0xaab0, 0xaab0), (0xaab2, 0xaab4), (0xaab7, 0xaab8), (0xaabe, 0xaabf),
        (0xaac1, 0xaac1), (0xaaeb, 0xaaef), (0xaaf5, 0xaaf6), (0xabe3, 0xabea), (0xabec, 0xabed),
        (0xfb1e, 0xfb1e), (0xfe00, 0xfe0f), (0xfe20, 0xfe2f), (0xfeff, 0xfeff), (0xfff9, 0xfffb),
        (0x101fd, 0x101fd), (0x102e0, 0x102e0), (0x10376, 0x1037a), (0x10a01, 0x10a03), (0x10a05, 0x10a06),
        (0x10a0c, 0x10a0f), (0x10a38, 0x10a3a), (0x10a3f, 0x10a3f), (0x10ae5, 0x10ae6), (0x10d24, 0x10d27),
        (0x10d69, 0x10d6d), (0x10eab, 0x10eac), (0x10efa, 0x10eff), (0x10f46, 0x10f50), (0x10f82, 0x10f85),
        (0x11000, 0x11002), (0x11038, 0x11046), (0x11070, 0x11070), (0x11073, 0x11074), (0x1107f, 0x11082),
        (0x110b0, 0x110ba), (0x110bd, 0x110bd), (0x110c2, 0x110c2), (0x110cd, 0x110cd), (0x11100, 0x11102),
        (0x11127, 0x11134), (0x11145, 0x11146), (0x11173, 0x11173), (0x11180, 0x11182), (0x111b3, 0x111c0),
        (0x111c9, 0x111cc), (0x111ce, 0x111cf), (0x1122c, 0x11237), (0x1123e, 0x1123e), (0x11241, 0x11241),
        (0x112df, 0x112ea), (0x11300, 0x11303), (0x1133b, 0x1133c), (0x1133e, 0x11344), (0x11347, 0x11348),
        (0x1134b, 0x1134d), (0x11357, 0x11357), (0x11362, 0x11363), (0x11366, 0x1136c), (0x11370, 0x11374),
        (0x113b8, 0x113c0), (0x113c2, 0x113c2), (0x113c5, 0x113c5), (0x113c7, 0x113ca), (0x113cc, 0x113d0),
        (0x113d2, 0x113d2), (0x113e1, 0x113e2), (0x11435, 0x11446), (0x1145e, 0x1145e), (0x114b0, 0x114c3),
        (0x115af, 0x115b5), (0x115b8, 0x115c0), (0x115dc, 0x115dd), (0x11630, 0x11640), (0x116ab, 0x116b7),
        (0x1171d, 0x1172b), (0x1182c, 0x1183a), (0x11930, 0x11935), (0x11937, 0x11938), (0x1193b, 0x1193e),
        (0x11940, 0x11940), (0x11942, 0x11943), (0x119d1, 0x119d7), (0x119da, 0x119e0), (0x119e4, 0x119e4),
        (0x11a01, 0x11a0a), (0x11a33, 0x11a39), (0x11a3b, 0x11a3e), (0x11a47, 0x11a47), (0x11a51, 0x11a5b),
        (0x11a8a, 0x11a99), (0x11b60, 0x11b67), (0x11c2f, 0x11c36), (0x11c38, 0x11c3f), (0x11c92, 0x11ca7),
        (0x11ca9, 0x11cb6), (0x11d31, 0x11d36), (0x11d3a, 0x11d3a), (0x11d3c, 0x11d3d), (0x11d3f, 0x11d45),
        (0x11d47, 0x11d47), (0x11d8a, 0x11d8e), (0x11d90, 0x11d91), (0x11d93, 0x11d97), (0x11ef3, 0x11ef6),
        (0x11f00, 0x11f01), (0x11f03, 0x11f03), (0x11f34, 0x11f3a), (0x11f3e, 0x11f42), (0x11f5a, 0x11f5a),
        (0x13430, 0x13440), (0x13447, 0x13455), (0x1611e, 0x1612f), (0x16af0, 0x16af4), (0x16b30, 0x16b36),
        (0x16f4f, 0x16f4f), (0x16f51, 0x16f87), (0x16f8f, 0x16f92), (0x16fe4, 0x16fe4), (0x16ff0, 0x16ff1),
        (0x1bc9d, 0x1bc9e), (0x1bca0, 0x1bca3), (0x1cf00, 0x1cf2d), (0x1cf30, 0x1cf46), (0x1d165, 0x1d169),
        (0x1d16d, 0x1d182), (0x1d185, 0x1d18b), (0x1d1aa, 0x1d1ad), (0x1d242, 0x1d244), (0x1da00, 0x1da36),
        (0x1da3b, 0x1da6c), (0x1da75, 0x1da75), (0x1da84, 0x1da84), (0x1da9b, 0x1da9f), (0x1daa1, 0x1daaf),
        (0x1e000, 0x1e006), (0x1e008, 0x1e018), (0x1e01b, 0x1e021), (0x1e023, 0x1e024), (0x1e026, 0x1e02a),
        (0x1e08f, 0x1e08f), (0x1e130, 0x1e136), (0x1e2ae, 0x1e2ae), (0x1e2ec, 0x1e2ef), (0x1e4ec, 0x1e4ef),
        (0x1e5ee, 0x1e5ef), (0x1e6e3, 0x1e6e3), (0x1e6e6, 0x1e6e6), (0x1e6ee, 0x1e6ef), (0x1e6f5, 0x1e6f5),
        (0x1e8d0, 0x1e8d6), (0x1e944, 0x1e94a), (0xe0001, 0xe0001), (0xe0020, 0xe007f), (0xe0100, 0xe01ef),
    ];
    let n = c as u32;
    let i = RANGES.partition_point(|&(_, end)| end < n);
    RANGES.get(i).is_some_and(|&(start, _)| start <= n)
}
