#![forbid(unsafe_code)]

use super::*;
use std::fs;
use std::path::PathBuf;

const LAUNCHER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../tools/run/launcher/main.rs");
const LIB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../loader_switch/src/lib.rs");
const SWITCH: &str = "makepad_loader_switch";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

impl Fixture {
    fn directory(case: &str) -> Self {
        let base = std::env::temp_dir().canonicalize().unwrap();
        let pid = std::process::id();
        for n in 0u64.. {
            let dir = base.join(format!("relax-macho-{case}-{pid}-{n}"));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{}: {e}", dir.display()),
            }
        }
        unreachable!()
    }
}

#[test]
fn reproducible_launcher() {
    isolated_test!(reproducible_launcher);
    let build = |dir: &Fixture| {
        let src = dir.0.join("main.rs");
        let lib = dir.0.join("lib.rs");
        fs::copy(LAUNCHER, &src).unwrap();
        fs::copy(LIB, &lib).unwrap();
        compile(src.to_str().unwrap(), &[(SWITCH, lib.to_str().unwrap())]).unwrap().bytes
    };
    let a = Fixture::directory("source");
    let b = Fixture::directory("source");
    let first = build(&a);
    let second = build(&b);
    use relax_base::sha256::sha256;
    assert_eq!(sha256(&first), sha256(&second));
    assert!(first == second);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native {
    use super::*;
    use std::{io::Write, os::unix::fs::{MetadataExt, OpenOptionsExt}, path::Path, process::{Command, Stdio}};

    fn executable(path: &Path, bytes: &[u8]) {
        let mut out = fs::OpenOptions::new().create_new(true).write(true).mode(0o755).open(path).unwrap();
        out.write_all(bytes).unwrap();
    }

    impl Fixture {
        fn new(case: &str, deps: &[(&str, &str)]) -> Self {
            let path = format!("{}/src/aot_macho/cases/{case}.rs", env!("CARGO_MANIFEST_DIR"));
            let image = compile(&path, deps).unwrap();
            let this = Self::directory(case);
            executable(&this.0.join("program"), &image.bytes);
            this
        }

        fn check(&self, args: &[&str], expected: &str) {
            let out = Command::new(self.0.join("program")).current_dir(&self.0).args(args).output().unwrap();
            assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
            assert!(out.stderr.is_empty());
            assert_eq!(out.stdout, expected.as_bytes());
        }
    }

    #[test]
    fn hello() {
        isolated_test!(hello);
        Fixture::new("hello", &[]).check(&[], "hello from relax aot\n");
    }

    #[test]
    fn address_identity() {
        isolated_test!(address_identity);
        Fixture::new("identity", &[]).check(&[], "");
    }

    #[test]
    fn folded_functions_run() {
        isolated_test!(folded_functions_run);
        Fixture::new("folded", &[]).check(&[], "");
    }

    #[test]
    fn count() {
        isolated_test!(count);
        let fixture = Fixture::new("count", &[]);
        fs::write(fixture.0.join("input"), "one two\né té two two\n").unwrap();
        fixture.check(&["input", "two", "one", "té", "zero"], "two=3\none=1\nté=1\nzero=0\n");
    }

    #[test]
    fn aligned_reallocation() {
        isolated_test!(aligned_reallocation);
        Fixture::new("aligned", &[]).check(&[], "780\n");
    }

    #[test]
    fn loader() {
        isolated_test!(loader);
        let fixture = Fixture::new("loader", &[(SWITCH, LIB)]);
        let root = fixture.0.join("home/cache/loader");
        let commit = "ab".repeat(20);
        let binary = format!("home/target/loader/{commit}/host/makepad");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(fixture.0.join(&binary).parent().unwrap()).unwrap();
        fs::write(fixture.0.join(&binary), "").unwrap();
        fs::write(root.join("current"), commit).unwrap();
        fixture.check(&["home"], &format!("{binary}\n"));
        fs::write(root.join("pending"), "").unwrap();
        fixture.check(&["home"], "home/cache/loader/src/target/host/makepad\n");
    }

    #[test]
    fn process_and_environment() {
        isolated_test!(process_and_environment);
        let fixture = Fixture::new("process", &[]);
        let out = Command::new(fixture.0.join("program")).current_dir(&fixture.0)
            .env("REMOVED", "old").env("PROBE", "old").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"2\n");
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn launcher() {
        isolated_test!(launcher);
        let image = compile(LAUNCHER, &[(SWITCH, LIB)]).unwrap();
        let probe = Fixture::new("probe", &[]);
        let contents = probe.0.join("Test.app/Contents");
        let macos = contents.join("MacOS");
        let home = probe.0.join("app home");
        let root = home.join("cache/loader");
        let plist = contents.join("Info.plist");
        let link = macos.join("makepad");
        let named = macos.join("demo-bin");
        let program = macos.join("launcher");
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(home.join("apps")).unwrap();
        executable(&program, &image.bytes);
        let current = "ab".repeat(20);
        let previous = "cd".repeat(20);
        let install = |name: &str| {
            let target = home.join("target/loader").join(name).join("host/makepad");
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(probe.0.join("program"), &target).unwrap();
            target
        };
        let active = install(&current);
        let old = install(&previous);
        let src = install("src");
        fs::write(&plist, format!("<dict><key>MakepadApp</key><string>demo</string>\n\
            <key>MakepadRunHome</key><string>{}</string></dict>", home.display())).unwrap();
        fs::write(root.join("current"), &current).unwrap();
        fs::write(root.join("previous"), &previous).unwrap();

        // The size comparison run supplies an independently built, stripped
        // rustc launcher. Both launchers exercise the same paths and assertions.
        let mut programs = vec![program];
        if let Some(reference) = std::env::var_os("RELAX_MACHO_REFERENCE") {
            let path = macos.join("reference");
            fs::copy(reference, &path).unwrap();
            programs.push(path);
        }
        let run = |start: &Path, target: &Path| {
            let loader = if start == named { target.to_str().unwrap() } else { "" };
            let expected = format!("{}\napp\ndemo\ninherited\n{}\n{loader}\n", start.display(), home.display());
            for program in &programs {
                let child = Command::new(program).current_dir(&probe.0).arg("-psn_0_1")
                    .env("PROBE", "inherited").env("RELAX_HOME", "stale").env_remove("RELAX_LOADER")
                    .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
                let pid = child.id();
                let out = child.wait_with_output().unwrap();
                assert_eq!(out.status.code(), Some(42), "{out:?}");
                assert_eq!(out.stdout, expected.as_bytes());
                assert_eq!(out.stderr, b"probe\n");
                assert_eq!(fs::read_to_string(probe.0.join("pid")).unwrap(), pid.to_string());
                if start == named {
                    let meta = fs::symlink_metadata(start).unwrap();
                    let dest = fs::metadata(target).unwrap();
                    assert_eq!((meta.dev(), meta.ino()), (dest.dev(), dest.ino()));
                } else {
                    assert_eq!(fs::read_link(start).unwrap(), target);
                }
            }
        };
        run(&link, &active);
        fs::write(root.join("pending"), &current).unwrap();
        run(&link, &old);
        fs::remove_file(root.join("previous")).unwrap();
        run(&link, &src);
        fs::write(home.join("apps/demo.launch"), "arg\trun\narg\tpkg\narg\t--bin\narg\tdemo-bin\n").unwrap();
        run(&named, &src);
        fs::remove_file(root.join("pending")).unwrap();
        run(&named, &active);
        fs::write(plist, "<dict/>").unwrap();
        for program in programs {
            let out = Command::new(program).current_dir(&probe.0).output().unwrap();
            assert_eq!(out.status.code(), Some(1));
            assert!(out.stdout.is_empty());
            assert_eq!(out.stderr, b"makepad-launcher: Info.plist has no valid MakepadApp\n");
        }
    }
}
