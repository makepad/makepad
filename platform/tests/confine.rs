#![cfg(all(target_os = "macos", relax))]

use makepad_platform::confine::{self, Access, ConfineRules, LockState};
use std::{env, fs, os::unix::fs::DirBuilderExt, path::{Path, PathBuf}, process::Command, time::{SystemTime, UNIX_EPOCH}};

struct Tree(PathBuf);

impl Tree {
    fn new(parent: &Path) -> Self {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = parent.join(format!("confine-probe-{}-{stamp}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn assert_outside_darwin_dirs(path: &Path) {
    use std::{ffi::{CStr, OsStr}, os::unix::ffi::OsStrExt};
    extern "C" { fn confstr(key: i32, buf: *mut std::ffi::c_char, len: usize) -> usize; }
    for (key, name) in [(65537, "DARWIN_TEMP"), (65538, "DARWIN_CACHE")] {
        let len = unsafe { confstr(key, std::ptr::null_mut(), 0) };
        assert_ne!(len, 0, "{name} must exist");
        let mut bytes = vec![0; len];
        assert_eq!(unsafe { confstr(key, bytes.as_mut_ptr().cast(), len) }, len);
        let dir = OsStr::from_bytes(CStr::from_bytes_with_nul(&bytes).unwrap().to_bytes());
        assert!(!path.starts_with(Path::new(dir).canonicalize().unwrap()), "TMPDIR must be outside {name}");
    }
}

#[test]
fn runtime_roots_cover_a_lazy_compile() {
    const CHILD: &str = "MAKEPAD_CONFINE_PROBE_HOME";
    const SCRATCH: &str = "MAKEPAD_CONFINE_PROBE_SCRATCH";
    const VERIFIED: &str = "verified post-lock compile and denied secret";
    if let Some(fakehome) = env::var_os(CHILD) {
        let fakehome = PathBuf::from(fakehome);
        let secret = fakehome.join("secret.txt");
        let scratch = PathBuf::from(env::var_os(SCRATCH).unwrap()).canonicalize().unwrap();
        let tmp = env::temp_dir().canonicalize().unwrap();
        assert_eq!(tmp, fakehome.with_file_name("tmp").canonicalize().unwrap(), "the child uses the fixture TMPDIR");
        assert_eq!(fs::read(&secret).unwrap(), b"secret", "the child can read the control before confinement");
        confine::enter(Some(ConfineRules {
            app: "confine-probe", temp: None, ..Default::default()
        }));
        assert!(matches!(confine::state(), LockState::Locked { mechanism: "Seatbelt", runtime_roots: true, .. }),
            "locked child state: {:?}", confine::state());
        assert_eq!(fs::read(&secret).unwrap_err().raw_os_error(), Some(1), "the same read now returns EPERM");
        assert!(confine::rules().iter().all(|r| !tmp.starts_with(&r.path)), "TMPDIR lies outside every path rule");
        assert_eq!(fs::write(tmp.join("probe"), b"denied").unwrap_err().raw_os_error(), Some(1), "TMPDIR denies writes");
        assert!(confine::rules().iter().any(|r| r.why == "developer run" && r.access == Access::ReadWrite && scratch.starts_with(&r.path)),
            "the loader supplied the writable run directory");
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(fs::read_to_string(manifest).unwrap().contains("makepad-platform"), "the platform manifest stays readable");

        // This body and its return value first exist after enter(). The loader must read
        // the new source from disk and compile it before it can return this run's value.
        let value = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
        let source = scratch.join("probe.rs");
        fs::write(&source, format!("pub fn probe() -> u64 {{ {value}u64 }}")).unwrap();
        let module = std::relax::Module::load("confine_probe", source.to_str().unwrap(), &[]).unwrap();
        let probe: fn() -> u64 = module.get("probe").unwrap();
        assert_eq!(probe(), value);
        module.unload();
        println!("{VERIFIED}");
        return;
    }

    // Relax puts CARGO_TARGET_TMPDIR inside the writable run directory. Keep the
    // denied control in a separate, private tree outside both it and Darwin's temp.
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let cache = tmp.parent().unwrap().join("cache");
    fs::create_dir_all(&cache).unwrap();
    let scratch = Tree::new(&cache);
    let control = Tree::new(Path::new(&env::var_os("HOME").unwrap()));
    let fakehome = control.0.join("fakehome");
    let denied_tmp = control.0.join("tmp");
    fs::create_dir(&denied_tmp).unwrap();
    let denied_tmp = denied_tmp.canonicalize().unwrap();
    assert!(!denied_tmp.starts_with(tmp.parent().unwrap().canonicalize().unwrap()), "TMPDIR must be outside the run directory");
    assert_outside_darwin_dirs(&denied_tmp);
    fs::create_dir(&fakehome).unwrap();
    fs::write(fakehome.join("secret.txt"), b"secret").unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", "runtime_roots_cover_a_lazy_compile", "--nocapture"])
        .env(CHILD, &fakehome)
        .env(SCRATCH, &scratch.0)
        .env("TMPDIR", &denied_tmp)
        .env("MAKEPAD_HOME", fakehome.join(".makepad"))
        .env_remove("MAKEPAD_CONFINE")
        .env_remove("MAKEPAD_CONFINED")
        .output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains(VERIFIED),
        "child exited with {}\n{stdout}\n{}", output.status, String::from_utf8_lossy(&output.stderr));
}
