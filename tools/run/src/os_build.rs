//! `makepad os build`: a MakepadOS kernel or its resident Relax image for one board, compiled by Relax
//! and checked as the board checks it before the output file is replaced.
#![forbid(unsafe_code)]

use makepad_os_core::{abi, elf, jit_identity, kernel_verify, lz4_boot::PF_MAKEPAD_HOT, self_update::{CompatTuple, KernelInterfaces}};
use relax_compiler::aot_kernel::{compile_kernel_o3, KernelArch, KernelBuildSpec, KernelFormat, SectionSummary};
use relax_compiler::aot_resident::{compile_resident_o3, name_files_from, ResidentArtifact, ResidentBuildSpec, ResidentSource, ResidentWorkspace, UNWIND_RUNTIME};
use relax_compiler::aot_unwind::UnwindTable;
use relax_runner::HelpLine::{Blank, Row, Section, Text, Usage};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

const USAGE: &str = "makepad os build <kernel|resident> --board <x86_64|apple-m4|rk3399|rk3566|microduck|rpi5> [options]";

pub const COMMAND: relax_runner::HostCommand = relax_runner::HostCommand {
    name: "os",
    row: ("os build <kernel|resident> --board <board>", "Compile a MakepadOS image with Relax"),
    title: "build MakepadOS",
    page: &[
        Blank, Usage(USAGE), Blank,
        Text("Compiles the checkout's MakepadOS kernel or resident Relax image with Relax. A kernel is"),
        Text("an ELF on x86_64 and a flat Image on the ARM64 boards; a resident is always an ELF."),
        Text("Run it anywhere inside the checkout."),
        Section("Options:"),
        Row("--out <path>", "The file to write\n(default: target/os/<board>/makepados,\nor makepad-relax.elf)"),
        Row("--features <csv>", "The image's features on top of the board's own"),
        Row("--selftest", "Run the boot self-tests\n(the image's selftest feature; no resident\nself-tests on rk3566, microduck and rpi5)"),
        Row("--compiler <name>", "relax (default), or rustc to compare:\ncargo's ELF on every board, unverified"),
    ],
    main,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Board { X86_64, AppleM4, Rk3399, Rk3566, Microduck, Rpi5 }

impl Board {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "x86_64" => Self::X86_64,
            "apple-m4" => Self::AppleM4,
            "rk3399" => Self::Rk3399,
            "rk3566" => Self::Rk3566,
            "microduck" => Self::Microduck,
            "rpi5" => Self::Rpi5,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::AppleM4 => "apple-m4",
            Self::Rk3399 => "rk3399",
            Self::Rk3566 => "rk3566",
            Self::Microduck => "microduck",
            Self::Rpi5 => "rpi5",
        }
    }

    fn arch(self) -> KernelArch {
        match self { Self::X86_64 => KernelArch::X86_64, _ => KernelArch::Aarch64 }
    }

    /// Cargo's target for `image`: the resident's std is Linux's, over os/std_shim.
    fn triple(self, image: Image) -> &'static str {
        match (self.arch(), image) {
            (KernelArch::X86_64, Image::Kernel) => "x86_64-unknown-none",
            (KernelArch::Aarch64, Image::Kernel) => "aarch64-unknown-none",
            (KernelArch::X86_64, Image::Resident) => "x86_64-unknown-linux-gnu",
            (KernelArch::Aarch64, Image::Resident) => "aarch64-unknown-linux-gnu",
        }
    }

    /// The board's features for `image`, and whether the image's default features join them.
    fn features(self, image: Image) -> (&'static [&'static str], bool) {
        match image { Image::Kernel => self.kernel_features(), Image::Resident => self.resident_features() }
    }

    fn kernel_features(self) -> (&'static [&'static str], bool) {
        match self {
            Self::X86_64 => (&[], true),
            Self::AppleM4 => (&["page-16k", "board-apple"], false),
            Self::Rk3399 => (&["board-rk3399"], false),
            Self::Rk3566 => (&["board-rk3566"], false),
            // (turns on board-rk3566)
            Self::Microduck => (&["board-microduck"], false),
            Self::Rpi5 => (&["board-rpi5"], false),
        }
    }

    fn resident_features(self) -> (&'static [&'static str], bool) {
        match self {
            Self::X86_64 => (&[], true),
            Self::AppleM4 => (&["relax", "gpu-apple-agx"], false),
            Self::Rk3399 => (&["relax", "gpu-mali"], false),
            // (these boards' images have no GPU driver)
            Self::Rk3566 | Self::Microduck | Self::Rpi5 => (&["relax"], false),
        }
    }

    /// Whether the resident's `selftest` feature may run here: it turns on `gpu-mali`, and with no
    /// app to boot an ARM64 image goes on to the RK3399's Mali and DHO900 test.
    fn resident_has_selftest(self) -> bool { !matches!(self, Self::Rk3566 | Self::Microduck | Self::Rpi5) }

    fn verify(self, image: &[u8]) -> Result<(), String> {
        match self {
            Self::X86_64 => kernel_verify::verify_x86_64_kernel_elf(image),
            Self::AppleM4 => kernel_verify::verify_arm64_kernel_image_for_page_size(image, 16384),
            Self::Rk3399 | Self::Rk3566 | Self::Microduck | Self::Rpi5 => kernel_verify::verify_arm64_kernel_image_for_page_size(image, 4096),
        }
        .map(drop)
        .map_err(|e| format!("the built kernel failed verification: {e:?}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compiler { Relax, Rustc }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Image { Kernel, Resident }

impl Image {
    fn name(self) -> &'static str { match self { Self::Kernel => "kernel", Self::Resident => "resident" } }

    /// The image's workspace in the checkout, and its binary there.
    fn package(self) -> (&'static str, &'static str) {
        match self { Self::Kernel => ("os/kernel", "makepados"), Self::Resident => ("os/relax_host", "makepad-relax") }
    }

    fn file(self) -> &'static str { match self { Self::Kernel => "makepados", Self::Resident => "makepad-relax.elf" } }
}

/// The crates the resident provides to JIT code (`PROVIDED` in os/relax_host/build.rs).
const PROVIDED: [&str; 8] = [
    "makepad-live-id", "makepad-script", "makepad-script-std", "makepad-script-census",
    "makepad-script-compute", "makepad-shader", "makepad-cpu-budget", "makepad-hal",
];

#[derive(Debug, PartialEq, Eq)]
struct Build {
    image: Image,
    board: Board,
    out: Option<PathBuf>,
    /// `--features`, and `selftest` for `--selftest`.
    features: Vec<String>,
    compiler: Compiler,
}

impl Build {
    fn parse(image: Image, args: &[String]) -> Result<Self, String> {
        let (mut board, mut out, mut features, mut compiler) = (None, None, Vec::<String>::new(), Compiler::Relax);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().filter(|v| !v.is_empty() && !v.starts_with("--")).ok_or_else(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--board" => {
                    let name = value()?;
                    board = Some(Board::parse(name).ok_or_else(|| format!("unknown board {name:?}"))?);
                }
                "--out" => out = Some(PathBuf::from(value()?)),
                "--features" => features.extend(value()?.split(',').map(str::trim).filter(|f| !f.is_empty()).map(str::to_owned)),
                "--selftest" => features.push("selftest".into()),
                "--compiler" => compiler = match value()?.as_str() {
                    "relax" => Compiler::Relax,
                    "rustc" => Compiler::Rustc,
                    name => return Err(format!("unknown compiler {name:?}")),
                },
                _ => return Err(format!("unknown argument {arg:?}")),
            }
        }
        let board = board.ok_or("--board is required")?;
        if image == Image::Resident && !board.resident_has_selftest() && features.iter().any(|f| f == "selftest") {
            return Err(format!("the {} resident has no self-tests: the selftest feature brings the RK3399's GPU driver and hardware test", board.name()));
        }
        Ok(Self { image, board, out, features, compiler })
    }

    fn features(&self) -> Vec<&str> {
        self.board.features(self.image).0.iter().copied().chain(self.features.iter().map(String::as_str)).collect()
    }

    fn spec(&self, root: &Path) -> Result<KernelBuildSpec, String> {
        let (format, entry) = match self.board.arch() {
            KernelArch::X86_64 => (KernelFormat::Elf64, "_start"),
            KernelArch::Aarch64 => (KernelFormat::Arm64LinuxImage, "_head"),
        };
        // Both architectures' kernels link at the same high base.
        KernelBuildSpec::from_cargo_manifest_ex(
            &root.join("os/kernel/Cargo.toml"), self.board.arch(), format, kernel_verify::X86_64_KERNEL_LINK_BASE,
            entry, &self.features(), self.board.features(self.image).1, &root.join("libs/relax/compiler/std"),
        )
    }

    fn cargo_args(&self, target_dir: &Path) -> Vec<OsString> {
        let triple = self.board.triple(self.image);
        let mut args: Vec<OsString> = ["--config", &format!("target.{triple}.rustflags=[\"-Dwarnings\"]"),
            "build", "--offline", "--release", "--bin", self.image.package().1, "--target", triple].map(Into::into).into();
        if !self.board.features(self.image).1 { args.push("--no-default-features".into()); }
        let features = self.features().join(",");
        if !features.is_empty() { args.extend(["--features".into(), features.into()]); }
        args.extend(["--target-dir".into(), target_dir.into()]);
        args
    }

    /// The resident for `revision` of the checkout, as Cargo's flags name it.
    fn resident_spec(&self, revision: String) -> ResidentBuildSpec {
        let mut flags = vec!["--bin".to_owned(), self.image.package().1.into()];
        if !self.board.features(self.image).1 { flags.push("--no-default-features".into()); }
        let features = self.features().join(",");
        if !features.is_empty() { flags.extend(["--features".into(), features]); }
        ResidentBuildSpec::new(self.board.arch(), ResidentSource::Workspace(ResidentWorkspace {
            package: "makepad-os-relax-host".into(), flags, revision, provided: PROVIDED.map(String::from).to_vec(),
        }))
    }

    fn resident(&self, root: &Path) -> Result<ResidentArtifact, String> {
        let mut spec = self.resident_spec(revision(root));
        spec.unwind_runtime = root.join(UNWIND_RUNTIME);
        let ResidentSource::Workspace(w) = &spec.source else { unreachable!("a resident is a workspace's") };
        println!("resident {}: Relax compiles {} {}", self.board.name(), w.package, w.flags.join(" "));
        // the std of this checkout, whichever one this `makepad` was built in
        std::env::set_var("RELAX_STD", root.join("libs/relax/compiler/std"));
        // os/relax_host is a workspace of its own, and Relax resolves the one it runs in
        let dir = root.join(self.image.package().0);
        std::env::set_current_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        relax_base::dirs::set_workspace_dir(dir.to_str().ok_or("non-UTF-8 checkout path")?.into());
        compile_resident_o3(&Arc::new(relax_compiler::Session::default()), &spec)
    }

    fn run(&self) -> Result<(), String> {
        let started = Instant::now();
        let here = std::env::current_dir().map_err(|e| e.to_string())?;
        let root = checkout(&here)?;
        let board = self.board.name();
        let image = self.image.name();
        if self.compiler == Compiler::Relax {
            std::env::set_current_dir(&root).map_err(|e| format!("{}: {e}", root.display()))?;
            // the caller's may name another checkout, and goes before the folder
            std::env::remove_var("RELAX_WORKSPACE");
            name_files_from(&root)?;
        }
        let out = self.out.as_ref().map_or_else(|| root.join("target/os").join(board).join(self.image.file()), |out| here.join(out));
        let (bytes, built) = match self.compiler {
            Compiler::Relax if self.image == Image::Resident => {
                let a = self.resident(&root)?;
                println!("resident {board}: compiled in {:.1} s, verifying", started.elapsed().as_secs_f64());
                let checked = verify_resident(self.board.arch(), &a.bytes, &a.sections)?;
                for s in &a.sections { println!("  {:<18} {:#x} {} bytes", s.name, s.address, s.size); }
                (a.bytes, format!("image {} bytes, {} O3 functions, {} of them folded, {} frames, {checked}", a.image_size, a.functions_compiled_o3, a.functions_folded, a.frames))
            }
            Compiler::Relax => {
                let spec = self.spec(&root)?;
                println!("kernel {board}: Relax compiles {} crates, features {}", spec.deps.len() + 1, spec.features.join(","));
                let kernel = compile_kernel_o3(&Arc::new(relax_compiler::Session::default()), &spec)?;
                println!("kernel {board}: compiled in {:.1} s, verifying", started.elapsed().as_secs_f64());
                self.board.verify(&kernel.bytes)?;
                for (name, bytes) in &kernel.largest_frames { println!("  frame {bytes:>6} {name}"); }
                (kernel.bytes, format!("image {} bytes, {} O3 functions, {} of them folded", kernel.image_size, kernel.functions_compiled_o3, kernel.functions_folded))
            }
            Compiler::Rustc => {
                println!("{image} {board}: rustc, features {}", self.features().join(","));
                (self.rustc(&root)?, "rustc ELF, unverified".into())
            }
        };
        write_atomic(&out, &bytes)?;
        println!("{image} {board}: {}", out.display());
        println!("  sha256 {}", relax_base::sha256::sha256_hex(&bytes));
        println!("  file {} bytes, {built}, {:.1} s", bytes.len(), started.elapsed().as_secs_f64());
        Ok(())
    }

    fn rustc(&self, root: &Path) -> Result<Vec<u8>, String> {
        let (dir, bin) = self.image.package();
        let dir = root.join(dir);
        let target_dir = dir.join("target/rustc");
        // RUSTFLAGS would replace the flags the image's .cargo/config.toml builds with.
        let status = Command::new("cargo").args(self.cargo_args(&target_dir)).current_dir(&dir)
            .env_remove("RUSTFLAGS").env_remove("CARGO_ENCODED_RUSTFLAGS")
            .status().map_err(|e| format!("cargo: {e}"))?;
        if !status.success() { return Err(format!("cargo build: {status}")); }
        let elf = target_dir.join(self.board.triple(self.image)).join("release").join(bin);
        std::fs::read(&elf).map_err(|e| format!("{}: {e}", elf.display()))
    }
}

/// The checkout `dir` lies in: the kernel and the `core` it compiles with come from one tree.
fn checkout(dir: &Path) -> Result<PathBuf, String> {
    dir.ancestors()
        .find(|d| d.join("os/kernel/Cargo.toml").is_file() && d.join("libs/relax/compiler/std/core/lib.rs").is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("{} is not inside a Makepad checkout", dir.display()))
}

/// The commit a resident reports, as os/relax_host/build.rs finds it: the checkout's HEAD, or a
/// shipped tree's stamp. Empty: neither.
fn revision(root: &Path) -> String {
    let valid = |s: &String| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit());
    let head = || {
        let out = Command::new("git").current_dir(root).args(["rev-parse", "--verify", "HEAD"]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned()).filter(valid)
    };
    let stamp = || {
        let text = std::fs::read_to_string(root.join("FLEET-REVISION.txt")).ok()?;
        text.lines().find_map(|l| l.strip_prefix("makepad ").map(|rev| rev.trim().to_owned())).filter(valid)
    };
    root.join(".git").exists().then(head).flatten().or_else(stamp).unwrap_or_default()
}

/// Checks a resident as its loaders read it, the unwind table and the crates it provides; what
/// they hold.
fn verify_resident(arch: KernelArch, image: &[u8], sections: &[SectionSummary]) -> Result<String, String> {
    let bad = |what: &str, why: &dyn std::fmt::Debug| format!("the built resident failed verification: {what}: {why:?}");
    let machine = match arch { KernelArch::X86_64 => elf::EM_X86_64, KernelArch::Aarch64 => elf::EM_AARCH64 };
    let parsed = elf::ParsedElf64::parse_in_range(image, machine, abi::VA_JIT_HOST_BASE, abi::VA_JIT_HOST_END).map_err(|e| bad("ELF", &e))?;
    let segments = &parsed.segments[..parsed.segment_count];
    let hot = segments.iter().any(|s| s.flags & PF_MAKEPAD_HOT != 0);
    if hot != (arch == KernelArch::Aarch64) { return Err(bad("hot segments", &hot)); }
    if parsed.tls.memsz == 0 { return Err(bad("PT_TLS", &"missing")); }
    let needs = CompatTuple::of_resident(image).map_err(|e| bad("mkp_jit_compat", &e))?.ok_or_else(|| bad("mkp_jit_compat", &"missing"))?;
    KernelInterfaces::OWN.admit(&needs).map_err(|e| bad("mkp_jit_compat", &e))?;
    let id = jit_identity::extract_jit_identity(image).map_err(|e| bad("mkp_jit_id", &e))?;
    if !id.crates.iter().map(|c| c.name.replace('_', "-")).eq(PROVIDED) { return Err(bad("provided crates", &id.crates.iter().map(|c| &c.name).collect::<Vec<_>>())); }
    if id.entries.is_empty() || id.defined_global_symbols.is_empty() { return Err(bad("the tables Relax code links with", &"empty")); }
    let table = sections.iter().find(|s| s.name == "mkp_unwind").ok_or_else(|| bad("mkp_unwind", &"missing"))?;
    let table = parsed.va_slice(image, table.address, table.size).ok_or_else(|| bad("mkp_unwind", &"outside the file"))?;
    UnwindTable::parse(table).map_err(|e| bad("mkp_unwind", &e))?;
    Ok(format!("{} Relax symbols, {} provided entries, {needs:?}", id.defined_global_symbols.len(), id.entries.len()))
}

/// Replaces `path` in one step: a reader finds the old file or the whole new one.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let name = path.file_name().ok_or_else(|| format!("{}: not a file name", path.display()))?;
    let mut tmp = OsString::from(".");
    tmp.push(name);
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = path.with_file_name(tmp);
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() { std::fs::create_dir_all(dir)?; }
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

fn usage() -> String { format!("usage: {USAGE}\n`makepad help os` lists the options.") }

/// `makepad os <args>`; the exit code.
fn main(args: &[String]) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if words.iter().any(|w| matches!(*w, "-h" | "--help")) {
        println!("{}", usage());
        return 0;
    }
    let image = match words[..] {
        ["build", "kernel", ..] => Image::Kernel,
        ["build", "resident", ..] => Image::Resident,
        _ => {
            eprintln!("{}", usage());
            return 2;
        }
    };
    let build = match Build::parse(image, &args[2..]) {
        Ok(build) => build,
        Err(e) => {
            eprintln!("makepad os build {}: {e}\n\n{}", image.name(), usage());
            return 2;
        }
    };
    let _compiler = relax_compiler::zone_alloc::compiler();
    match build.run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("makepad os build {}: {e}", image.name());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Build, String> { parse_image(Image::Kernel, line) }

    fn parse_image(image: Image, line: &str) -> Result<Build, String> {
        Build::parse(image, &line.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
    }

    #[test]
    fn os_build_parses_its_arguments() {
        let build = parse("--board x86_64").unwrap();
        assert_eq!(build, Build { image: Image::Kernel, board: Board::X86_64, out: None, features: vec![], compiler: Compiler::Relax });
        let build = parse("--features loader-store,ethernet-recovery --selftest --out /o/k --compiler rustc --board x86_64").unwrap();
        assert_eq!(build.out.as_deref(), Some(Path::new("/o/k")));
        assert_eq!(build.features, ["loader-store", "ethernet-recovery", "selftest"]);
        assert_eq!(build.compiler, Compiler::Rustc);
        for (line, error) in [("", "--board is required"), ("--board", "needs a value"), ("--board --selftest", "needs a value"),
            ("--board m4", "unknown board"), ("--board rpi5 --compiler gcc", "unknown compiler"), ("--board rpi5 kernel", "unknown argument")] {
            let e = parse(line).unwrap_err();
            assert!(e.contains(error), "{line:?}: {e}");
        }
    }

    #[test]
    fn os_build_maps_each_board_to_its_kernel() {
        let root = checkout(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        for (board, arch, features, triple) in [
            ("x86_64", KernelArch::X86_64, &["board-rk3399", "default", "gic-v3", "uart8250"][..], "x86_64-unknown-none"),
            ("apple-m4", KernelArch::Aarch64, &["board-apple", "gic-v3", "page-16k", "uart8250"], "aarch64-unknown-none"),
            ("rk3399", KernelArch::Aarch64, &["board-rk3399", "gic-v3", "uart8250"], "aarch64-unknown-none"),
            ("rk3566", KernelArch::Aarch64, &["board-rk3566", "gic-v3", "uart8250"], "aarch64-unknown-none"),
            ("microduck", KernelArch::Aarch64, &["board-microduck", "board-rk3566", "gic-v3", "uart8250"], "aarch64-unknown-none"),
            ("rpi5", KernelArch::Aarch64, &["board-rpi5"], "aarch64-unknown-none"),
        ] {
            let build = parse(&format!("--board {board}")).unwrap();
            assert_eq!((build.board.name(), build.board.triple(Image::Kernel)), (board, triple));
            let spec = build.spec(&root).unwrap();
            let (format, entry) = if arch == KernelArch::X86_64 { (KernelFormat::Elf64, "_start") } else { (KernelFormat::Arm64LinuxImage, "_head") };
            assert_eq!((spec.arch, spec.format, spec.entry_symbol.as_str()), (arch, format, entry), "{board}");
            assert_eq!(spec.link_base, kernel_verify::X86_64_KERNEL_LINK_BASE);
            assert_eq!(spec.root_crate_name, "makepados");
            assert_eq!(spec.features, features, "{board}");

            let spec = parse(&format!("--board {board} --selftest")).unwrap().spec(&root).unwrap();
            let mut selftest = [features, &["selftest"]].concat();
            selftest.sort_unstable();
            assert_eq!(spec.features, selftest, "{board}");
        }
        let error = parse("--board rpi5 --features no-such").unwrap().spec(&root).unwrap_err();
        assert!(error.contains("no-such"), "{error}");
    }

    #[test]
    fn os_build_maps_each_board_to_its_resident() {
        for (board, arch, features, selftest) in [
            ("x86_64", KernelArch::X86_64, "", true),
            ("apple-m4", KernelArch::Aarch64, "relax,gpu-apple-agx", true),
            ("rk3399", KernelArch::Aarch64, "relax,gpu-mali", true),
            ("rk3566", KernelArch::Aarch64, "relax", false),
            ("microduck", KernelArch::Aarch64, "relax", false),
            ("rpi5", KernelArch::Aarch64, "relax", false),
        ] {
            let check = |args: &str, features: &str| {
                let spec = parse_image(Image::Resident, &format!("--board {board}{args}")).unwrap().resident_spec("7".into());
                let ResidentSource::Workspace(w) = spec.source else { panic!("{board}") };
                let mut flags = vec!["--bin", "makepad-relax"];
                if arch == KernelArch::Aarch64 { flags.push("--no-default-features"); }
                if !features.is_empty() { flags.extend(["--features", features]); }
                assert_eq!((spec.arch, spec.link_base), (arch, abi::VA_JIT_HOST_BASE), "{board}");
                assert_eq!(w.flags, flags, "{board}");
            };
            check("", features);
            // A board without the RK3399's hardware never gets its test, however it is asked for.
            for args in [" --selftest", " --features selftest", " --selftest --compiler rustc"] {
                if selftest {
                    check(args, [features, "selftest"].join(",").trim_start_matches(','));
                } else {
                    let e = parse_image(Image::Resident, &format!("--board {board}{args}")).unwrap_err();
                    assert!(e.contains(board) && e.contains("no self-tests"), "{board}{args}: {e}");
                }
            }
        }
        assert!(verify_resident(KernelArch::X86_64, b"\x7fELF", &[]).is_err());
    }

    /// The build script this command answers registers the same crates.
    #[test]
    fn os_build_provides_what_the_build_script_does() {
        let script = std::fs::read_to_string(checkout(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap().join("os/relax_host/build.rs")).unwrap();
        let (_, list) = script.split_once("const PROVIDED: &[&str] = &[").unwrap();
        let names: Vec<_> = list.split_once("];").unwrap().0.split(',').map(|n| n.trim().trim_matches('"')).filter(|n| !n.is_empty()).collect();
        assert_eq!(names, PROVIDED);
    }

    #[test]
    fn os_build_rustc_takes_the_same_features() {
        let cargo = |image, line| parse_image(image, line).unwrap().cargo_args(Path::new("t")).iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
        let args = |line| cargo(Image::Kernel, line);
        let x86 = args("--board x86_64");
        assert!(x86.contains("--target x86_64-unknown-none") && !x86.contains("features"), "{x86}");
        let m4 = args("--board apple-m4 --selftest");
        assert!(m4.contains("--target aarch64-unknown-none --no-default-features --features page-16k,board-apple,selftest"), "{m4}");
        let duck = args("--board microduck");
        assert!(duck.contains("--target aarch64-unknown-none --no-default-features --features board-microduck"), "{duck}");
        let x86 = cargo(Image::Resident, "--board x86_64 --compiler rustc");
        assert!(x86.contains("--bin makepad-relax --target x86_64-unknown-linux-gnu") && !x86.contains("features"), "{x86}");
        let m4 = cargo(Image::Resident, "--board apple-m4 --compiler rustc");
        assert!(m4.contains("--bin makepad-relax --target aarch64-unknown-linux-gnu --no-default-features --features relax,gpu-apple-agx"), "{m4}");
    }

    #[test]
    fn os_build_replaces_the_output_and_leaves_no_temporary() {
        let dir = std::env::temp_dir().join(format!("makepad-os-build-{}", std::process::id()));
        let out = dir.join("new/makepados");
        for bytes in [&b"first"[..], b"second"] {
            write_atomic(&out, bytes).unwrap();
            assert_eq!(std::fs::read(&out).unwrap(), bytes);
        }
        assert_eq!(std::fs::read_dir(out.parent().unwrap()).unwrap().count(), 1);
        // A folder in the output's place: the write fails and cleans up.
        assert!(write_atomic(&dir.join("new"), b"x").is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
