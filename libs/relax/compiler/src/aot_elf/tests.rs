use super::*;
use std::fs;
use std::path::{Path, PathBuf};

const LAUNCHER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../tools/run/launcher/main.rs");
const LIB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../loader_switch/src/lib.rs");
const SWITCH: &str = "makepad_loader_switch";

/// The programs the Mach-O linker also runs, the smallest one and floating-point code.
const PROGRAMS: [&str; 11] = ["empty", "float", "hello", "identity", "folded", "aligned", "count", "loader", "probe", "process", "launcher"];

fn program(arch: ElfArch, name: &str) -> Vec<u8> {
    let root = env!("CARGO_MANIFEST_DIR");
    let (path, deps): (_, &[(&str, &str)]) = match name {
        "empty" | "float" => (format!("{root}/src/aot_elf/cases/{name}.rs"), &[]),
        "loader" => (format!("{root}/src/aot_macho/cases/loader.rs"), &[(SWITCH, LIB)]),
        "launcher" => (LAUNCHER.into(), &[(SWITCH, LIB)]),
        _ => (format!("{root}/src/aot_macho/cases/{name}.rs"), &[]),
    };
    compile(arch, &path, deps).unwrap_or_else(|why| panic!("{arch:?} {name}: {why}")).bytes
}

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

impl Fixture {
    fn directory(case: &str) -> Self {
        let base = std::env::temp_dir().canonicalize().unwrap();
        let pid = std::process::id();
        for n in 0u64.. {
            let dir = base.join(format!("relax-elf-{case}-{pid}-{n}"));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{}: {e}", dir.display()),
            }
        }
        unreachable!()
    }
}

/// Both targets build on every host, and `compile` validates each image. RELAX_ELF_KEEP
/// names a folder to keep the programs in, to compare hosts or inspect with other tools.
#[test]
fn every_program_links_for_both_architectures() {
    isolated_test!(every_program_links_for_both_architectures);
    let keep = std::env::var_os("RELAX_ELF_KEEP").map(PathBuf::from);
    for arch in [ElfArch::X86_64, ElfArch::Aarch64] {
        for name in PROGRAMS {
            let bytes = program(arch, name);
            if let Some(dir) = &keep { fs::write(dir.join(format!("{name}.{arch:?}")), &bytes).unwrap(); }
        }
    }
}

#[test]
fn reproducible_launcher() {
    isolated_test!(reproducible_launcher);
    let build = |dir: &Path, arch| {
        let src = dir.join("main.rs");
        let lib = dir.join("lib.rs");
        fs::copy(LAUNCHER, &src).unwrap();
        fs::copy(LIB, &lib).unwrap();
        compile(arch, src.to_str().unwrap(), &[(SWITCH, lib.to_str().unwrap())]).unwrap().bytes
    };
    let (a, b) = (Fixture::directory("source"), Fixture::directory("source"));
    for arch in [ElfArch::X86_64, ElfArch::Aarch64] {
        assert!(build(&a.0, arch) == build(&b.0, arch), "{arch:?}");
    }
}

/// A second instance of each generic function, for another type of the same layout, adds nothing.
#[test]
fn equal_instances_are_placed_once() {
    isolated_test!(equal_instances_are_placed_once);
    let source = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/aot_macho/cases/folded.rs")).unwrap();
    let dir = Fixture::directory("folded");
    for arch in [ElfArch::X86_64, ElfArch::Aarch64] {
        let build = |second: &str| {
            let path = dir.0.join("main.rs");
            fs::write(&path, source.replace("type Second = i32;", &format!("type Second = {second};"))).unwrap();
            let image = compile(arch, path.to_str().unwrap(), &[]).unwrap();
            (image.functions, image.code_bytes)
        };
        assert_eq!(build("i32"), build("u32"), "{arch:?}");
    }
}

#[test]
fn foreign_statics_are_loaded_from_the_got() {
    // lea r9, [rip + 0] becomes mov r9, [rip + 0]; nothing else can be turned into a load.
    let mut text = vec![0x4c, 0x8d, 0x0d, 0, 0, 0, 0];
    assert_eq!(load_address(&mut text, 3, RelocKind::X64Rel32), Ok(RelocKind::X64Rel32));
    assert_eq!(text, [0x4c, 0x8b, 0x0d, 0, 0, 0, 0]);
    assert!(load_address(&mut text, 3, RelocKind::X64Rel32).is_err());
    assert!(load_address(&mut text, 2, RelocKind::X64Rel32).is_err());
    assert!(load_address(&mut text, 3, RelocKind::X64Branch32).is_err());
    // add x3, x5, #0 becomes ldr x3, [x5].
    let mut text = 0x910000a3u32.to_le_bytes().to_vec();
    assert_eq!(load_address(&mut text, 0, RelocKind::A64Adrp), Ok(RelocKind::A64Adrp));
    assert_eq!(load_address(&mut text, 0, RelocKind::A64AddLo12), Ok(RelocKind::A64LdrLo12X));
    assert_eq!(text, 0xf94000a3u32.to_le_bytes());
    assert!(load_address(&mut text, 0, RelocKind::A64AddLo12).is_err());
}

/// The encoder has no position-independent form for this. It has to be an error: the
/// alternative is an absolute address in the text.
#[test]
fn x64_floating_point_code_that_takes_an_address_is_refused() {
    isolated_test!(x64_floating_point_code_that_takes_an_address_is_refused);
    let dir = Fixture::directory("float");
    let path = dir.0.join("main.rs");
    fs::write(&path, "static mut X: f64 = 0.0; fn main() { unsafe { X = f64::from(std::process::id()) * 0.5 } }").unwrap();
    let error = compile(ElfArch::X86_64, path.to_str().unwrap(), &[]).err().unwrap();
    assert!(error.contains("no position-independent form"), "{error}");
    compile(ElfArch::Aarch64, path.to_str().unwrap(), &[]).unwrap();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod native {
    use super::*;
    use std::{io::Write, os::unix::fs::{MetadataExt, OpenOptionsExt}, process::{Command, Output}};

    fn executable(path: &Path, bytes: &[u8]) {
        let mut out = fs::OpenOptions::new().create_new(true).write(true).mode(0o755).open(path).unwrap();
        out.write_all(bytes).unwrap();
    }

    /// Another test thread can fork while this process has a program open for writing;
    /// until that child execs, starting the program fails with ETXTBSY.
    fn run(command: &mut Command) -> Output {
        loop {
            match command.output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => std::thread::yield_now(),
                out => return out.unwrap(),
            }
        }
    }

    impl Fixture {
        fn new(case: &str) -> Self {
            let this = Self::directory(case);
            executable(&this.0.join("program"), &program(ElfArch::X86_64, case));
            this
        }

        fn check(&self, args: &[&str], expected: &str) {
            let out = run(Command::new(self.0.join("program")).current_dir(&self.0).args(args));
            assert_eq!(out.status.code(), Some(0), "{out:?}");
            assert!(out.stderr.is_empty(), "{out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        }
    }

    #[test]
    fn empty() {
        isolated_test!(empty);
        Fixture::new("empty").check(&[], "");
    }

    #[test]
    fn float() {
        isolated_test!(float);
        Fixture::new("float").check(&[], "5\n");
    }

    #[test]
    fn hello() {
        isolated_test!(hello);
        Fixture::new("hello").check(&[], "hello from relax aot\n");
    }

    #[test]
    fn address_identity() {
        isolated_test!(address_identity);
        Fixture::new("identity").check(&[], "");
    }

    #[test]
    fn folded_functions_run() {
        isolated_test!(folded_functions_run);
        Fixture::new("folded").check(&[], "");
    }

    #[test]
    fn count() {
        isolated_test!(count);
        let fixture = Fixture::new("count");
        fs::write(fixture.0.join("input"), "one two\né té two two\n").unwrap();
        fixture.check(&["input", "two", "one", "té", "zero"], "two=3\none=1\nté=1\nzero=0\n");
        // A failed unwrap aborts.
        let out = run(Command::new(fixture.0.join("program")).current_dir(&fixture.0).arg("absent"));
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&out.status), Some(6), "{out:?}");
    }

    #[test]
    fn aligned_reallocation() {
        isolated_test!(aligned_reallocation);
        Fixture::new("aligned").check(&[], "780\n");
    }

    #[test]
    fn loader() {
        isolated_test!(loader);
        let fixture = Fixture::new("loader");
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
        let fixture = Fixture::new("process");
        let out = run(Command::new(fixture.0.join("program")).current_dir(&fixture.0)
            .env("REMOVED", "old").env("PROBE", "old"));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"2\n");
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn launcher() {
        isolated_test!(launcher);
        let probe = Fixture::new("probe");
        let home = probe.0.join("app home");
        let (root, apps) = (home.join("cache/loader"), home.join("apps"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&apps).unwrap();
        let mut programs = vec![apps.join("launcher")];
        executable(&programs[0], &program(ElfArch::X86_64, "launcher"));
        // The size comparison run supplies an independently built, stripped
        // rustc launcher. Both launchers exercise the same paths and assertions.
        if let Some(reference) = std::env::var_os("RELAX_ELF_REFERENCE") {
            programs.push(apps.join("reference"));
            fs::copy(reference, &programs[1]).unwrap();
        }
        let current = "ab".repeat(20);
        let previous = "cd".repeat(20);
        let install = |name: &str| {
            let target = home.join("target/loader").join(name).join("host/makepad");
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(probe.0.join("program"), &target).unwrap();
            target
        };
        let (active, old) = (install(&current), install(&previous));
        fs::write(root.join("current"), &current).unwrap();
        fs::write(root.join("previous"), &previous).unwrap();
        let named = home.join("cache/launch/demo/+launch/demo-bin");
        let check = |start: &Path, loader: &Path| {
            for program in &programs {
                let out = run(Command::new(program).current_dir(&probe.0).arg("demo")
                    .env("PROBE", "inherited").env("RELAX_HOME", "stale").env_remove("RELAX_LOADER"));
                assert_eq!(out.status.code(), Some(42), "{out:?}");
                let expected = format!("{}\napp\ndemo\ninherited\n{}\n{}\n", start.display(), home.display(), loader.display());
                assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
                assert_eq!(out.stderr, b"probe\n");
                let (a, b) = (fs::metadata(start).unwrap(), fs::metadata(loader).unwrap());
                assert_eq!((a.dev(), a.ino()), (b.dev(), b.ino()));
            }
        };
        check(&active, &active);
        fs::write(root.join("pending"), &current).unwrap();
        check(&old, &old);
        fs::write(apps.join("demo.launch"), "arg\trun\narg\tpkg\narg\t--bin\narg\tdemo-bin\n").unwrap();
        check(&named, &old);
        fs::remove_file(root.join("pending")).unwrap();
        check(&named, &active);
        for program in programs {
            let out = run(Command::new(program).current_dir(&probe.0).arg("../demo"));
            assert_eq!(out.status.code(), Some(1));
            assert!(out.stdout.is_empty());
            assert_eq!(out.stderr, b"makepad-launcher: usage: makepad-launcher <app-id>\n");
        }
    }
}
