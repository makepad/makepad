//! Linked programs kept on disk: after a link the program's driver binary goes to the app's cache
//! dir, and the next launch loads it (`glProgramBinary`) instead of compiling the GLSL again. Binaries
//! are kept per driver and Android OS build, and a driver that won't take its own back stops getting them.

use super::sys::{self, GLenum, GLint, GLuint, Gl};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 4] = b"MPGL";
/// magic, binary format, the check hash, both source lengths, the binary's hash
const HEADER: usize = 4 + 4 + 8 + 4 + 4 + 8;
/// Marks a driver directory whose driver rejected a binary it wrote itself.
const REJECTED: &str = "rejected";
/// Holds the app build that last kept or loaded a binary in a driver directory.
const APP_BUILD: &str = "app-build";

/// Which file a program's sources go to, and what that file must hold to be theirs.
#[derive(Clone, Copy)]
pub(super) struct Key {
    name: u64,
    check: u64,
    lens: [u32; 2],
}

impl Key {
    pub fn of(vertex: &str, fragment: &str) -> Self {
        Self { name: fxhash::hash64(&(vertex, fragment)), check: fxhash::hash64(&(fragment, vertex, MAGIC)), lens: [vertex.len() as u32, fragment.len() as u32] }
    }
}

pub(super) struct ProgramCache {
    /// `None` keeps nothing: there's no cache dir, or the driver has no binary formats or
    /// doesn't take its own binaries back
    dir: Option<PathBuf>,
    /// the driver has binary formats and hasn't refused one it made in this process
    pub binaries: bool,
    /// binaries go to disk but this launch found none, or only an earlier app build's (Android),
    /// so it compiles every program, or those the update changed
    pub cold: bool,
    /// this app build, until a program of it is kept or loaded and the directory says so
    new_build: Option<String>,
    /// a binary of this driver loaded, so its binaries come back
    verified: bool,
}

impl ProgramCache {
    /// The directory of this driver's binaries, under `MAKEPAD_HAL_CACHE_DIR` or the app's cache dir.
    pub fn new(gl: &Gl) -> Self {
        let none = |binaries| Self { dir: None, binaries, cold: false, new_build: None, verified: false };
        if gl.integer(sys::NUM_PROGRAM_BINARY_FORMATS) <= 0 { return none(false); }
        let driver = gl.driver();
        #[cfg(target_os = "android")]
        let driver = driver + &crate::backend::android::xr::system_property("ro.build.fingerprint").unwrap_or_default();
        let Some(base) = base_dir() else { return none(true) };
        let parent = base.join("makepad-hal");
        let dir = parent.join(format!("gl-{:016x}", fxhash::hash64(&driver)));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("[hal-gl] program cache {}: {e}", dir.display());
            return none(true);
        }
        sweep(&parent, &dir);
        if dir.join(REJECTED).exists() { return none(false); }
        let cold = !std::fs::read_dir(&dir).into_iter().flatten().flatten().any(|e| e.path().extension().is_some_and(|x| x == "bin"));
        let new_build = app_build().filter(|build| !same_build(&dir, build));
        Self { cold: cold || new_build.is_some(), dir: Some(dir), binaries: true, new_build, verified: false }
    }

    /// Whether linked programs' binaries go to disk.
    pub fn keeps(&self) -> bool {
        self.dir.is_some()
    }

    #[cfg(target_os = "android")]
    pub fn dir(&self) -> Option<PathBuf> {
        self.dir.clone()
    }

    /// A new program made from the cached binary of `key`, if it's there and the driver takes it.
    /// A file the driver refuses is deleted, so the program's next link writes it again.
    pub fn load(&mut self, gl: &Gl, key: Key) -> Option<GLuint> {
        let dir = self.dir.as_deref()?;
        let (format, binary) = read(dir, key)?;
        let program = load(gl, format, &binary);
        if program.is_some() { self.came_back(); } else { self.forget(key); }
        program
    }

    /// Deletes the cached binary of `key`.
    pub fn forget(&self, key: Key) {
        if let Some(dir) = &self.dir { let _ = std::fs::remove_file(path(dir, key)); }
    }

    /// A binary this driver made loaded, so its binaries come back.
    #[cfg(target_os = "android")]
    pub fn loaded(&mut self) {
        self.came_back();
    }

    fn came_back(&mut self) {
        self.verified = true;
        self.note_build();
    }

    /// Names this app build in the directory. Only once it has a program there: a first launch
    /// that ends before that leaves the next one cold too.
    fn note_build(&mut self) {
        if let (Some(dir), Some(build)) = (&self.dir, self.new_build.take()) { write_build(dir, &build); }
    }

    /// Keeps the binary of a program linked from the sources of `key`. Until one of this driver's
    /// binaries has loaded, it's loaded back first, so a driver that refuses its own stops getting them.
    pub fn store(&mut self, gl: &Gl, key: Key, program: GLuint) {
        if self.dir.is_none() { return; }
        let Some((format, binary)) = binary(gl, program) else { return };
        if !self.verified {
            let Some(copy) = load(gl, format, &binary) else { return self.reject() };
            unsafe { (gl.glDeleteProgram)(copy) };
            self.verified = true;
        }
        if let Some(dir) = &self.dir { write(dir, key, format, &binary); }
        self.note_build();
    }

    /// The driver refused a binary it made in this process (the Android emulator's does), so we
    /// stop keeping its binaries instead of compiling and writing them every launch.
    pub fn reject(&mut self) {
        eprintln!("[hal-gl] this GL driver doesn't load its own program binaries, so they're no longer kept");
        self.binaries = false;
        if let Some(dir) = self.dir.take() { let _ = std::fs::write(dir.join(REJECTED), b""); }
    }
}

fn path(dir: &Path, key: Key) -> PathBuf {
    dir.join(format!("{:016x}.bin", key.name))
}

/// The cached binary of `key` and its format, if its file is there and intact (a damaged one is deleted).
pub(super) fn read(dir: &Path, key: Key) -> Option<(GLenum, Vec<u8>)> {
    let path = path(dir, key);
    let bytes = std::fs::read(&path).ok()?;
    let intact = bytes.len() > HEADER && &bytes[..4] == MAGIC && bytes[8..16] == key.check.to_le_bytes()
        && bytes[16..20] == key.lens[0].to_le_bytes() && bytes[20..24] == key.lens[1].to_le_bytes()
        && bytes[24..32] == fxhash::hash64(&bytes[HEADER..]).to_le_bytes();
    if !intact {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some((GLenum::from_le_bytes(bytes[4..8].try_into().unwrap()), bytes[HEADER..].to_vec()))
}

/// A new program made from a driver binary, if the driver takes it.
pub(super) fn load(gl: &Gl, format: GLenum, binary: &[u8]) -> Option<GLuint> {
    unsafe {
        let program = (gl.glCreateProgram)();
        (gl.glProgramBinary)(program, format, binary.as_ptr() as *const _, binary.len() as i32);
        let mut ok = 0;
        (gl.glGetProgramiv)(program, sys::LINK_STATUS, &mut ok);
        if ok == 0 { (gl.glDeleteProgram)(program); }
        (ok != 0).then_some(program)
    }
}

/// A linked program's driver binary and its format, if the driver hands one back.
pub(super) fn binary(gl: &Gl, program: GLuint) -> Option<(GLenum, Vec<u8>)> {
    let mut len: GLint = 0;
    unsafe { (gl.glGetProgramiv)(program, sys::PROGRAM_BINARY_LENGTH, &mut len) };
    if len <= 0 { return None; }
    let mut binary = vec![0u8; len as usize];
    let (mut written, mut format) = (0, 0);
    unsafe { (gl.glGetProgramBinary)(program, len, &mut written, &mut format, binary.as_mut_ptr() as *mut _) };
    if written <= 0 { return None; }
    binary.truncate(written as usize);
    Some((format, binary))
}

/// Keeps a binary made from the sources of `key` (through a temp file, so a launch never reads half of one).
pub(super) fn write(dir: &Path, key: Key, format: GLenum, binary: &[u8]) {
    let path = path(dir, key);
    let mut bytes = Vec::with_capacity(HEADER + binary.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&format.to_le_bytes());
    bytes.extend_from_slice(&key.check.to_le_bytes());
    bytes.extend_from_slice(&key.lens[0].to_le_bytes());
    bytes.extend_from_slice(&key.lens[1].to_le_bytes());
    bytes.extend_from_slice(&fxhash::hash64(binary).to_le_bytes());
    bytes.extend_from_slice(binary);
    // the render thread and the compile worker both write, so each temp file gets a number of its own
    static WRITES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = path.with_extension(format!("{n}.{}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&temp, &bytes).and_then(|_| std::fs::rename(&temp, &path)) {
        let _ = std::fs::remove_file(&temp);
        eprintln!("[hal-gl] program cache {}: {e}", path.display());
    }
}

/// The installed app's version and update time. `None` off Android, where nothing shows a cold cache.
fn app_build() -> Option<String> {
    #[cfg(target_os = "android")]
    return Some(crate::backend::android::AndroidBackend::params().app_build).filter(|build| !build.is_empty());
    #[cfg(not(target_os = "android"))]
    None
}

/// Whether the binaries in `dir` were last used by this app build.
fn same_build(dir: &Path, build: &str) -> bool {
    std::fs::read(dir.join(APP_BUILD)).is_ok_and(|noted| noted == build.as_bytes())
}

fn write_build(dir: &Path, build: &str) {
    let path = dir.join(APP_BUILD);
    if let Err(e) = std::fs::write(&path, build) { eprintln!("[hal-gl] program cache {}: {e}", path.display()); }
}

/// `MAKEPAD_HAL_CACHE_DIR`, else the app's cache dir (Android), XDG_CACHE_HOME or ~/.cache.
fn base_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MAKEPAD_HAL_CACHE_DIR") { return Some(dir.into()); }
    #[cfg(target_os = "android")]
    {
        let cache = crate::backend::android::AndroidBackend::params().cache_path;
        if !cache.is_empty() { return Some(cache.into()); }
        std::env::var_os("TMPDIR").map(Into::into)
    }
    #[cfg(not(target_os = "android"))]
    std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
}

/// Deletes the temp files of processes that died mid-write, and on Android (where the cache dir
/// is the app's alone) the binaries of every other driver or OS build.
fn sweep(parent: &Path, dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_suffix(".tmp")).and_then(|n| n.rsplit('.').next()) else { continue };
        if !Path::new("/proc").join(pid).exists() { let _ = std::fs::remove_file(entry.path()); }
    }
    if cfg!(target_os = "android") {
        for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
            if entry.path() != dir && entry.file_name().to_str().is_some_and(|n| n.starts_with("gl-")) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(dir: &Path, build: &str) -> ProgramCache {
        let new_build = Some(build.to_string()).filter(|build| !same_build(dir, build));
        ProgramCache { dir: Some(dir.into()), binaries: true, cold: new_build.is_some(), new_build, verified: false }
    }

    /// An app update is cold until one of its programs is kept or loaded, then its launches are warm.
    #[test]
    fn a_new_app_build_is_cold_until_it_has_a_program() {
        let dir = std::env::temp_dir().join(format!("makepad-gl-cache-build-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(open(&dir, "1.0 (1) 10").cold, "a folder no build has named");
        assert!(open(&dir, "1.0 (1) 10").cold, "the launch before ended with no program");
        open(&dir, "1.0 (1) 10").came_back();
        assert!(!open(&dir, "1.0 (1) 10").cold, "the same build again");
        let mut update = open(&dir, "1.0 (1) 20");
        assert!(update.cold, "the same version installed again");
        update.came_back();
        update.came_back();
        assert!(!open(&dir, "1.0 (1) 20").cold);
        // the driver directory's sweep keeps the note
        sweep(&dir, &dir);
        assert!(!open(&dir, "1.0 (1) 20").cold);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
