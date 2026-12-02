//! Read-only discovery of an explicitly installed CEF distribution.
use std::fmt;
use std::path::{Path, PathBuf};

pub fn platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("macosarm64"),
        ("macos", "x86_64") => Some("macosx64"),
        ("linux", "x86_64") => Some("linux64"),
        ("linux", "aarch64") => Some("linuxarm64"),
        ("windows", "x86_64") => Some("windows64"),
        ("windows", "aarch64") => Some("windowsarm64"),
        _ => None,
    }
}

fn pointer(prebuilt: &Path, platform: &str) -> Option<PathBuf> {
    if let Ok(text) = std::fs::read_to_string(prebuilt.join(format!("current-{platform}.txt"))) {
        let name = text.lines().next().unwrap_or("").trim();
        if !name.is_empty() {
            let dist = prebuilt.join(name);
            if dist.join("include").is_dir() {
                return Some(dist);
            }
        }
    }
    // Keep accepting the older symlink/directory pointer.
    let dist = prebuilt.join(format!("current-{platform}"));
    dist.join("include").is_dir().then_some(dist)
}

fn from_ancestors(start: &Path, platform: &str) -> Option<PathBuf> {
    for root in start.ancestors() {
        if let Some(dist) = pointer(&root.join("local/cef-prebuilt"), platform) {
            return Some(dist);
        }
        // Worktrees share the main checkout's installed distribution. Resolve
        // relative gitdir paths against the directory containing the .git file.
        if let Ok(text) = std::fs::read_to_string(root.join(".git")) {
            if let Some(gitdir) = text.trim().strip_prefix("gitdir:") {
                if let Ok(gitdir) = root.join(gitdir.trim()).canonicalize() {
                    if let Some(main) = gitdir
                        .ancestors()
                        .find(|path| path.file_name().is_some_and(|name| name == ".git"))
                        .and_then(Path::parent)
                    {
                        if let Some(dist) = pointer(&main.join("local/cef-prebuilt"), platform) {
                            return Some(dist);
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn framework_dir_for_bundle_executable(executable: &Path) -> Option<PathBuf> {
    let macos_dir = executable.parent()?;
    let contents_dir = macos_dir.parent()?;
    let bundle_dir = contents_dir.parent()?;
    if macos_dir.file_name().and_then(|value| value.to_str()) != Some("MacOS")
        || contents_dir.file_name().and_then(|value| value.to_str()) != Some("Contents")
        || bundle_dir.extension().and_then(|value| value.to_str()) != Some("app")
    {
        return None;
    }

    let bundle_parent = bundle_dir.parent()?;
    if bundle_parent.file_name().and_then(|value| value.to_str()) == Some("Frameworks") {
        Some(bundle_parent.join("Chromium Embedded Framework.framework"))
    } else {
        Some(
            contents_dir
                .join("Frameworks")
                .join("Chromium Embedded Framework.framework"),
        )
    }
}

const FETCH: &str = "cargo run --release -p makepad-cef-fetch -- --fetch";

#[derive(Debug, PartialEq, Eq)]
pub enum Missing {
    Unsupported,
    NotInstalled { platform: &'static str, prebuilt: PathBuf },
    WrongDirectory(PathBuf),
    Incomplete(PathBuf),
}

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => write!(f, "CEF distribution is unsupported on this platform"),
            Self::NotInstalled { platform, prebuilt } => write!(f,
                "CEF is not installed: no distribution for {platform} under {}. Fetch it with {FETCH}, or set MAKEPAD_CEF_DIST_DIR to an extracted distribution.",
                prebuilt.display()),
            Self::WrongDirectory(dir) => write!(f,
                "{} is not a CEF distribution (missing include/). Set MAKEPAD_CEF_DIST_DIR to an extracted distribution, or fetch explicitly with {FETCH}.",
                dir.display()),
            Self::Incomplete(path) => write!(f,
                "CEF installation is incomplete: missing or inaccessible {}.", path.display()),
        }
    }
}

impl Missing {
    pub fn for_person(&self, in_checkout: bool) -> String {
        match self {
            Self::Unsupported => "The browser is not available on this kind of computer.".into(),
            Self::NotInstalled { .. } if in_checkout => format!("The browser needs Chromium (CEF), which is not installed on this computer. Install it from the Makepad folder with: {FETCH}"),
            Self::NotInstalled { .. } => "The browser needs Chromium (CEF), which is missing from this installation. Reinstall the app to restore it.".into(),
            Self::WrongDirectory(_) | Self::Incomplete(_) if in_checkout => format!("The Chromium (CEF) files on this computer are incomplete. Install them again from the Makepad folder with: {FETCH}"),
            Self::WrongDirectory(_) | Self::Incomplete(_) => "The Chromium (CEF) files on this computer are incomplete. Reinstall the app to restore it.".into(),
        }
    }
}

/// Paths used for lookup. With no overrides or manifest fallback, only the
/// executable's bundle and ancestors are searched.
#[derive(Default)]
pub struct Search {
    pub dist_dir: Option<PathBuf>,
    pub manifest_dir: Option<PathBuf>,
    #[cfg(target_os = "macos")]
    pub framework_dir: Option<PathBuf>,
    #[cfg(target_os = "macos")]
    pub framework_bin: Option<PathBuf>,
    #[cfg(target_os = "macos")]
    pub resources_dir: Option<PathBuf>,
}

/// The module directory is the framework on macOS and Release on Linux and Windows.
#[derive(Debug)]
pub struct LocatedRuntime {
    pub library: PathBuf,
    pub module_dir: PathBuf,
    pub resources_dir: PathBuf,
}

impl Search {
    pub fn from_env() -> Self {
        Self {
            dist_dir: std::env::var_os("MAKEPAD_CEF_DIST_DIR").map(PathBuf::from),
            manifest_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR"))),
            #[cfg(target_os = "macos")]
            framework_dir: std::env::var_os("MAKEPAD_CEF_FRAMEWORK_DIR").map(PathBuf::from),
            #[cfg(target_os = "macos")]
            framework_bin: std::env::var_os("MAKEPAD_CEF_FRAMEWORK_BIN").map(PathBuf::from),
            #[cfg(target_os = "macos")]
            resources_dir: std::env::var_os("MAKEPAD_CEF_RESOURCES_DIR").map(PathBuf::from),
        }
    }

    fn distribution(&self, exe: &Path, platform: &'static str) -> Result<PathBuf, Missing> {
        let dist = if let Some(dir) = &self.dist_dir {
            if !dir.join("include").is_dir() {
                return Err(Missing::WrongDirectory(dir.clone()));
            }
            dir.clone()
        } else {
            exe.parent()
                .and_then(|dir| from_ancestors(dir, platform))
                .or_else(|| from_ancestors(self.manifest_dir.as_deref()?, platform))
                .ok_or_else(|| {
                    // The manifest lives at <checkout>/libs/cef_locate.
                    let root = self.manifest_dir.as_deref().and_then(|dir| dir.ancestors().nth(2))
                        .or_else(|| exe.parent()).unwrap_or(Path::new(""));
                    Missing::NotInstalled { platform, prebuilt: root.join("local/cef-prebuilt") }
                })?
        };
        dist.canonicalize().map_err(|_| Missing::Incomplete(dist))
    }

    pub fn find_runtime(&self, exe: &Path) -> Result<LocatedRuntime, Missing> {
        let platform = platform().ok_or(Missing::Unsupported)?;
        #[cfg(target_os = "macos")]
        let paths = {
            let mut missing_bundle_path = None;
            if let Some(dir) = framework_dir_for_bundle_executable(exe) {
                let library = dir.join("Chromium Embedded Framework");
                let resources = dir.join("Resources");
                if library.is_file() && resources.is_dir() {
                    return Ok(LocatedRuntime { library, module_dir: dir, resources_dir: resources });
                }
                if dir.is_dir() {
                    missing_bundle_path = Some(if library.is_file() { resources } else { library });
                }
            }
            let module_dir = match &self.framework_dir {
                Some(dir) => dir.clone(),
                None => match self.distribution(exe, platform) {
                    Ok(dist) => dist.join("Release/Chromium Embedded Framework.framework"),
                    Err(err @ Missing::NotInstalled { .. }) => return Err(missing_bundle_path.map_or(err, Missing::Incomplete)),
                    Err(err) => return Err(err),
                },
            };
            LocatedRuntime {
                library: self.framework_bin.clone().unwrap_or_else(|| module_dir.join("Chromium Embedded Framework")),
                resources_dir: self.resources_dir.clone().unwrap_or_else(|| module_dir.join("Resources")),
                module_dir,
            }
        };
        #[cfg(not(target_os = "macos"))]
        let paths = {
            let dist = self.distribution(exe, platform)?;
            let module_dir = dist.join("Release");
            LocatedRuntime {
                library: module_dir.join(if cfg!(windows) { "libcef.dll" } else { "libcef.so" }),
                resources_dir: dist.join("Resources"),
                module_dir,
            }
        };
        if !paths.library.is_file() {
            return Err(Missing::Incomplete(paths.library));
        }
        Ok(paths)
    }
}

pub fn find_distribution(exe: &Path) -> Result<PathBuf, Missing> {
    Search::from_env().distribution(exe, platform().ok_or(Missing::Unsupported)?)
}

pub fn find_runtime(exe: &Path) -> Result<LocatedRuntime, Missing> {
    Search::from_env().find_runtime(exe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn runtime_for_an_unbuilt_host() {
        let Some(platform) = platform() else {
            assert_eq!(Search::default().find_runtime(Path::new("app")).unwrap_err(), Missing::Unsupported);
            return;
        };
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("cef-locate-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let exe = root.join("target/release/browser-host");
        let search = Search { manifest_dir: Some(root.join("libs/cef_locate")), ..Search::default() };
        let missing = search.find_runtime(&exe).unwrap_err();
        let prebuilt = root.join("local/cef-prebuilt");
        assert_eq!(missing, Missing::NotInstalled { platform, prebuilt: prebuilt.clone() }, "empty checkout");
        assert!(missing.for_person(true).contains("makepad-cef-fetch"), "checkout includes the install command");
        assert!(!missing.for_person(true).contains("MAKEPAD_CEF_DIST_DIR"), "environment override is developer text");
        assert!(!missing.for_person(false).contains("cargo"), "packaged apps offer reinstall");

        let dist = root.join("shared-dist");
        fs::create_dir_all(dist.join("include")).unwrap();
        fs::create_dir_all(&prebuilt).unwrap();
        fs::write(prebuilt.join(format!("current-{platform}.txt")), dist.to_str().unwrap()).unwrap();
        let relative = if cfg!(target_os = "macos") {
            "Release/Chromium Embedded Framework.framework/Chromium Embedded Framework"
        } else if cfg!(windows) {
            "Release/libcef.dll"
        } else {
            "Release/libcef.so"
        };
        let library = dist.canonicalize().unwrap().join(relative);
        // No manifest fallback: this lookup must find the executable's checkout.
        let search = Search::default();
        assert_eq!(search.find_runtime(&exe).unwrap_err(), Missing::Incomplete(library.clone()), "pointer without the library");
        fs::create_dir_all(library.parent().unwrap()).unwrap();
        fs::write(&library, []).unwrap();
        assert!(!exe.exists(), "host has never been built");
        assert_eq!(search.find_runtime(&exe).unwrap().library, library, "absolute pointer from the unbuilt host's ancestors");
        fs::remove_dir_all(root).unwrap();
    }
}
