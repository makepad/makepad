//! The commands that compile a web client: the checkout's own Relax host, or cargo and rustc.
//! Neither installs or fetches anything.

use crate::{bundle::BundleSpec, pack::PackProfile};
use std::{fs, path::{Path, PathBuf}, process::{Command, Stdio}};

pub const WASM_TARGET: &str = "wasm32-unknown-unknown";
// Enable atomics in the target spec for std and the app together. Passing it
// again as a per-crate -C target-feature is unstable on the host compiler.
pub const WASM_TARGET_SPEC_FEATURES: &str = "+atomics,+bulk-memory,+mutable-globals,+simd128";

macro_rules! wasm_flags {
    ($features:literal) => {
        concat!("-C codegen-units=1 -C debuginfo=0 -C link-arg=--export=__stack_pointer ",
            "-C link-arg=--compress-relocations -C link-arg=--strip-debug ",
            "-C link-arg=--export-table -C link-arg=--growable-table ", $features)
    };
}

pub const WASM_RUSTFLAGS_SINGLE_THREADED: &str = wasm_flags!("-C target-feature=+simd128");
pub const WASM_RUSTFLAGS_THREADED: &str = wasm_flags!(
    "-C link-arg=--shared-memory -C link-arg=--max-memory=4294967296 -C link-arg=--import-memory \
     -C link-arg=--export=__wasm_init_tls -C link-arg=--export=__tls_size -C link-arg=--export=__tls_align \
     -C link-arg=--export=__tls_base"
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compiler { Relax, Rustc }

impl Compiler {
    pub fn parse(name: &str) -> Result<Self, String> {
        match name {
            "relax" => Ok(Self::Relax),
            "rustc" => Ok(Self::Rustc),
            _ => Err(format!("unknown Wasm compiler {name:?}, expected relax or rustc")),
        }
    }

    /// `flag`, else what `env` (a variable's value) says, else Relax.
    pub fn select(flag: Option<Self>, env: Result<String, std::env::VarError>) -> Result<Self, String> {
        if let Some(compiler) = flag { return Ok(compiler) }
        match env {
            Ok(value) => Self::parse(&value),
            Err(std::env::VarError::NotPresent) => Ok(Self::Relax),
            Err(_) => Err("the Wasm compiler must be relax or rustc".into()),
        }
    }

    pub fn mode(self, threaded: bool) -> &'static str {
        match (self, threaded) {
            (Self::Relax, true) => "relax-shared",
            (Self::Relax, false) => "relax-single",
            (Self::Rustc, true) => "rustc-shared",
            (Self::Rustc, false) => "rustc-single",
        }
    }

    /// Only the explicit rustc path needs a Rust toolchain or a wasm32 sysroot.
    pub fn probe(self, root: &Path, probe: &dyn Fn(&str, &[&str]) -> Option<String>) -> Result<ToolchainMode, String> {
        if self == Self::Relax {
            let host = root.join("target/host").join(format!("makepad{}", std::env::consts::EXE_SUFFIX));
            if !host.is_file() {
                return Err(format!("Relax Wasm needs {}. Build the Makepad host or choose rustc", host.display()))
            }
            return Ok(ToolchainMode::Relax { host })
        }
        if probe("cargo", &["--version"]).is_none() { return Err("cargo not found on PATH".into()) }
        let sysroot = probe("rustc", &["--print", "sysroot"]).map(|out| PathBuf::from(out.trim()))
            .filter(|path| !path.as_os_str().is_empty()).ok_or("rustc not found on PATH")?;
        if sysroot.join("lib/rustlib/src/rust/library/std").is_dir() {
            Ok(ToolchainMode::BuildStd { sysroot })
        } else if std::fs::read_dir(sysroot.join("lib/rustlib").join(WASM_TARGET).join("lib")).is_ok_and(|mut files|
            files.any(|file| file.is_ok_and(|f| f.file_name().to_str().is_some_and(|name| name.starts_with("libstd-") && name.ends_with(".rlib"))))) {
            Ok(ToolchainMode::PrebuiltStd { sysroot })
        } else {
            Err("neither rust-src nor wasm32-unknown-unknown std is installed".into())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolchainMode {
    Relax { host: PathBuf },
    BuildStd { sysroot: PathBuf },
    PrebuiltStd { sysroot: PathBuf },
}

impl ToolchainMode {
    pub fn target(&self, root: &Path, dir: &Path, threaded: bool, profile: PackProfile) -> Result<Target, String> {
        match self {
            Self::Relax { host } => {
                fs::create_dir_all(dir.join("relax")).map_err(|e| format!("Relax build folder: {e}"))?;
                Ok(Target::Relax { host: host.clone(), threaded })
            }
            Self::BuildStd { .. } => write_wasm_target_spec(root, dir, threaded),
            Self::PrebuiltStd { .. } if profile == PackProfile::Production =>
                Err("production rustc builds require rust-src for multicore WebAssembly threads".into()),
            Self::PrebuiltStd { .. } => Ok(Target::PrebuiltStd),
        }
    }
}

/// A prebuilt std can only run on unshared memory.
pub enum Target {
    Relax { host: PathBuf, threaded: bool },
    PrebuiltStd,
    BuildStd { spec: PathBuf, threaded: bool },
}

impl Target {
    pub fn compiler(&self) -> Compiler {
        if matches!(self, Self::Relax { .. }) { Compiler::Relax } else { Compiler::Rustc }
    }

    pub fn threaded(&self) -> bool {
        matches!(self, Self::Relax { threaded: true, .. } | Self::BuildStd { threaded: true, .. })
    }

    pub fn linked(&self, spec: &BundleSpec, dir: &Path) -> PathBuf {
        let out = match self {
            Self::Relax { .. } => dir.join("relax"),
            _ => dir.join(WASM_TARGET).join("release"),
        };
        out.join(format!("{}.wasm", spec.package))
    }
}

pub(crate) fn wasm_target_spec(mut spec: String, threaded: bool) -> Result<String, String> {
    if threaded {
        if spec.contains("\"features\"") { return Err("rustc already specifies wasm target features".into()) }
        let end = spec.rfind('}').ok_or("invalid wasm target spec")?;
        spec.insert_str(end, &format!(",\n  \"features\": \"{WASM_TARGET_SPEC_FEATURES}\"\n"));
    }
    Ok(spec)
}

pub fn write_wasm_target_spec(root: &Path, target_dir: &Path, threaded: bool) -> Result<Target, String> {
    let output = Command::new("rustc").current_dir(root).env("RUSTC_BOOTSTRAP", "1")
        .args(["-Z", "unstable-options", "--print", "target-spec-json", "--target", WASM_TARGET])
        .stdin(Stdio::null()).output().map_err(|e| format!("rustc target spec: {e}"))?;
    if !output.status.success() { return Err(format!("rustc target spec: {}", String::from_utf8_lossy(&output.stderr))) }
    let spec = wasm_target_spec(String::from_utf8(output.stdout).map_err(|e| e.to_string())?, threaded)?;
    let dir = target_dir.join("wasm-target-spec").join(if threaded { "threads" } else { "single" });
    fs::create_dir_all(&dir).map_err(|e| format!("target spec folder: {e}"))?;
    let path = dir.join(format!("{WASM_TARGET}.json"));
    fs::write(&path, spec).map_err(|e| format!("target spec: {e}"))?;
    Ok(Target::BuildStd { spec: path, threaded })
}

pub fn build_command(spec: &BundleSpec, root: &Path, target_dir: &Path, target: &Target) -> Command {
    if let Target::Relax { host, threaded } = target {
        let mut cmd = Command::new(host);
        cmd.current_dir(root).arg("wasm-aot").arg(target.linked(spec, target_dir))
            .args([spec.package, "--bin", spec.package, "--release", "--cfg", "target_feature=simd128"])
            .env("RELAX_CHECK_TARGET", WASM_TARGET).env("RELAX_WEB_THREADS", if *threaded { "1" } else { "0" })
            .env("RELAX_WASM_CACHE_DIR", target_dir.join("relax")).env("RELAX_WASM_NO_LOCATION_DETAIL", "1")
            .env("RELAX_STD", root.join("libs/relax/compiler/std")).env("RELAX_CACHE", "off").env("RELAX_SPEC", "0")
            .env("RELAX_OFFLINE", "1").env("CARGO_NET_OFFLINE", "true")
            .env_remove("RELAX_WORKSPACE").env_remove("RELAX_VFS").env_remove("RELAX_WASM_EXPORT")
            .stdin(Stdio::null());
        return cmd
    }
    let mut cargo = Command::new("cargo");
    cargo.current_dir(root).args(["build", "--offline"]);
    let mut rustflags = match target {
        Target::BuildStd { threaded: true, .. } => WASM_RUSTFLAGS_THREADED,
        _ => WASM_RUSTFLAGS_SINGLE_THREADED,
    }.to_owned();
    if let Target::BuildStd { spec, .. } = target {
        cargo.arg(format!("--target={}", spec.display())).args(["-Z", "json-target-spec", "-Z", "build-std=panic_abort,std"])
            .env("RUSTC_BOOTSTRAP", "1");
        rustflags.push_str(" -Zlocation-detail=none");
    } else {
        cargo.arg(format!("--target={WASM_TARGET}"));
    }
    // Remap file!() and registry paths in either mode.
    for (prefix, to) in [
        (Some(root.as_os_str().to_owned()), "makepad"),
        (std::env::var_os("CARGO_HOME"), "cargo"),
        (std::env::var_os("RUSTUP_HOME"), "rustup"),
        (std::env::var_os("HOME"), "home"),
    ] {
        if let Some(p) = prefix.as_deref().and_then(|p| p.to_str()) {
            if !p.is_empty() && !p.chars().any(char::is_whitespace) {
                rustflags.push_str(&format!(" --remap-path-prefix={p}={to}"));
            }
        }
    }
    // ThinLTO inlines across crates. Fat LTO miscompiles the single-threaded script VM.
    // Keep the font section for the packer, which strips the module after reading it.
    cargo.args(["--release", "-p", spec.package,
        "--config", "profile.release.opt-level=\"s\"", "--config", "profile.release.lto=\"thin\"",
        "--config", "profile.release.package.makepad-script.opt-level=3",
        "--config", "profile.release.package.makepad-draw.opt-level=3",
        "--config", "profile.release.incremental=false", "--config", "profile.release.panic=\"abort\""])
        .env("CARGO_TARGET_DIR", target_dir).env_remove("CARGO_ENCODED_RUSTFLAGS").env("RUSTFLAGS", rustflags).stdin(Stdio::null());
    cargo
}
