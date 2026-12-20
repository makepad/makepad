//! makepad-jit's link: a static, non-relocatable executable under linker/jit_{x86_64,aarch64}.ld
//! with no C library. std's and the libc crate's `-l` lines are answered by empty archives written
//! here; every C symbol comes from makepad-os-std-shim, and the unwinder from a local static
//! `libgcc_eh.a` or `libunwind.a` (nothing is downloaded).
//!
//! With the `relax` feature (the JIT) it also writes the source identity of each crate the JIT
//! provides natively (`PROVIDED`; src/provided_host.rs registers them), as tools/run/build.rs does.
//!
//! Building on Linux x86-64:
//!   cargo build --release --target x86_64-unknown-linux-gnu
//!
//! Cross-building for Linux aarch64 with the target std and a static unwinder installed:
//!   cargo build --release --target aarch64-unknown-linux-gnu --no-default-features --features relax,gpu-mali
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../libs/relax/base/src/json.rs"]
#[allow(dead_code)]
mod json;
#[path = "../../libs/relax/base/src/srchash.rs"]
#[allow(dead_code)]
mod srchash;
#[path = "../../libs/relax/build_stamp.rs"]
#[allow(dead_code)]
mod build_stamp;
use build_stamp::vfs;

/// The crates makepad-jit provides to JIT code (src/provided_host.rs registers them).
const PROVIDED: &[&str] = &[
    "makepad-live-id",
    "makepad-script",
    "makepad-script-std",
    "makepad-script-census",
    "makepad-script-compute",
    "makepad-shader",
    "makepad-cpu-budget",
    "makepad-hal",
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=linker/jit_x86_64.ld");
    println!("cargo:rerun-if-changed=linker/jit_aarch64.ld");
    println!("cargo:rerun-if-env-changed=MAKEPADOS_X86_64_UNWIND");
    println!("cargo:rerun-if-env-changed=CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER");
    println!("cargo:rerun-if-env-changed=MAKEPADOS_ARM64_UNWIND");
    println!("cargo:rerun-if-env-changed=CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_os != "linux" || !matches!(target_arch.as_str(), "x86_64" | "aarch64") {
        panic!("makepad-jit builds only for x86_64-unknown-linux-gnu or aarch64-unknown-linux-gnu (got {target_arch}-{target_os})");
    }

    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    println!("cargo:rustc-env=MAKEPAD_OS_GIT_REV={}", image_revision(&dir.join("../..")));
    link_image(&dir, &out, &target_arch);
    // the provided crates' source identities, for the JIT only (a static app image, built with
    // default-features = false, provides nothing and runs no nested cargo)
    if std::env::var_os("CARGO_FEATURE_RELAX").is_some() {
        emit_provided_srchashes(&dir, &out);
    }
}

/// Follow both a worktree's HEAD and its branch. A shipped tree may have only
/// the fleet revision file, and an offline source archive may have neither.
fn image_revision(root: &Path) -> String {
    let valid = |s: &String| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit());
    let git = |args: &[&str]| {
        let out = Command::new("git").current_dir(root).args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    if root.join(".git").exists() {
        let branch = git(&["symbolic-ref", "-q", "HEAD"]);
        for key in ["HEAD", "packed-refs"].into_iter().chain(branch.as_deref()) {
            if let Some(path) = git(&["rev-parse", "--git-path", key]) {
                let path = root.join(path);
                if path.exists() { println!("cargo:rerun-if-changed={}", path.display()); }
            }
        }
        if let Some(sha) = git(&["rev-parse", "--verify", "HEAD"]).filter(valid) { return sha; }
    }
    let stamp = root.join("FLEET-REVISION.txt");
    println!("cargo:rerun-if-changed={}", stamp.display());
    std::fs::read_to_string(stamp).ok().and_then(|s| {
        s.lines().find_map(|l| l.strip_prefix("makepad ").map(|rev| rev.trim().to_string())).filter(valid)
    }).unwrap_or_default()
}

/// RELAX_SRC_<crate> and `<crate>.src.bin`: the source identity (srchash.rs) of each provided
/// crate as this build compiles it (its resolved features and dependencies), what
/// `provided::check_sources` compares the device's `/src` copy with. The nested
/// `cargo build --unit-graph` runs in this folder, so .cargo/config.toml here (`--cfg makepad_os`)
/// applies to it as to this build.
fn emit_provided_srchashes(dir: &Path, out: &Path) {
    println!("cargo:rerun-if-changed=.cargo/config.toml");
    println!("cargo:rerun-if-changed=../../libs/relax/base/src/json.rs");
    println!("cargo:rerun-if-changed=../../libs/relax/base/src/srchash.rs");
    println!("cargo:rerun-if-changed=../../libs/relax/build_stamp.rs");
    let g = build_stamp::graph(dir);
    for name in PROVIDED {
        let root = g.pkgs.iter().position(|p| p.name == *name).unwrap_or_else(|| panic!("{name} is not a dependency"));
        let manifest = srchash::closure_manifest(&g.pkgs, root);
        std::fs::write(out.join(format!("{name}.src.bin")), srchash::encode_manifest(&manifest)).expect("write provided source manifest");
        for i in g.closure(root) {
            let p = &g.pkgs[i];
            if p.dir.contains("/.cargo/registry/") || p.dir.contains("/.cargo/git/") {
                continue;
            }
            let src = PathBuf::from(&p.dir).join("src");
            if src.is_dir() {
                println!("cargo:rerun-if-changed={}", src.display());
            }
            let key = format!("{}@{}", p.name.replace('-', "_"), p.version);
            for ((package, path), _) in &manifest {
                if (package == &key || package == &format!("host:{key}")) && !path.starts_with('\0') {
                    println!("cargo:rerun-if-changed={}", PathBuf::from(&p.dir).join(path).display());
                }
            }
        }
        println!("cargo:rustc-env=RELAX_SRC_{}={:016x}", name.replace('-', "_"), srchash::manifest_hash(&manifest));
    }
}

/// The static image's link lines for `target_arch`.
fn link_image(dir: &Path, out: &Path, target_arch: &str) {
    for lib in ["c", "m", "rt", "pthread", "dl", "util", "gcc_s", "unwind"] {
        std::fs::write(out.join(format!("lib{lib}.a")), b"!<arch>\n").expect("write an empty archive");
    }
    // Only the resident replaces libc. Integration tests use the host runtime.
    println!("cargo:rustc-link-arg-bins=-L{}", out.display());

    // A cross-check needs only rust-std. When the build host has no archive
    // path, let the static image linker resolve it from its target sysroot.
    let unwind_a = find_unwind(target_arch).unwrap_or_else(|| PathBuf::from("-l:libgcc_eh.a"));
    let ld_script = dir.join(format!("linker/jit_{target_arch}.ld"));
    let linker = std::env::var(format!("CARGO_TARGET_{}_UNKNOWN_LINUX_GNU_LINKER", target_arch.to_uppercase())).unwrap_or_default();
    let encoded_flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let direct_lld = linker_is_lld(&linker) || encoded_flags.contains("linker-flavor=ld.lld") || (linker.is_empty() && cfg!(target_os = "macos"));

    if direct_lld {
        // `-z nostart-stop-gc`: the #[relax_api] entries sit in the `relax_api` section, reached
        // only through __start_/__stop_relax_api (the linker script also KEEPs it)
        if target_arch == "aarch64" { println!("cargo:rustc-link-arg-bins=--icf=safe"); }
        for arg in ["-static", "--gc-sections", "--eh-frame-hdr", "-z", "noexecstack", "-z", "nostart-stop-gc", "--error-limit=0"] {
            println!("cargo:rustc-link-arg-bins={arg}");
        }
        println!("cargo:rustc-link-arg-bins=-T{}", ld_script.display());
        println!("cargo:rustc-link-arg-bins={}", unwind_a.display());
    } else {
        // The linker script KEEPs `relax_api`, `_start`, `.eh_frame` and the init/fini arrays
        if target_arch == "aarch64" { println!("cargo:rustc-link-arg-bins=-Wl,--gc-sections"); }
        for arg in ["-nostdlib", "-nostartfiles", "-static", "-no-pie", "-Wl,--eh-frame-hdr", "-Wl,-z,noexecstack", "-Wl,--error-limit=0"] {
            println!("cargo:rustc-link-arg-bins={arg}");
        }
        println!("cargo:rustc-link-arg-bins=-Wl,-T,{}", ld_script.display());
        println!("cargo:rustc-link-arg-bins={}", unwind_a.display());
    }
}

fn linker_is_lld(linker: &str) -> bool {
    Path::new(linker)
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name == "rust-lld" || name == "ld.lld" || name.ends_with("-lld"))
}

fn find_unwind(target_arch: &str) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(if target_arch == "aarch64" { "MAKEPADOS_ARM64_UNWIND" } else { "MAKEPADOS_X86_64_UNWIND" }) {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }

    let cc_candidates: Vec<String> = match std::env::var("CC") {
        Ok(cc) if !cc.is_empty() => vec![cc],
        _ if cfg!(target_os = "linux") && std::env::consts::ARCH == target_arch => vec!["cc".to_string()],
        _ => vec![format!("{target_arch}-linux-gnu-gcc")],
    };
    for cc in cc_candidates {
        if let Ok(output) = Command::new(&cc).arg("-print-file-name=libgcc_eh.a").output() {
            if output.status.success() {
                let path_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let path = PathBuf::from(&path_str);
                if path_str.contains('/') && path.is_file() {
                    return Some(path);
                }
            }
        }
    }

    // Discover Clang's static libunwind.a under $HOME/.makepad/android_*/ndk/...
    let home = PathBuf::from(std::env::var("HOME").ok()?);
    let makepad_dir = home.join(".makepad");
    let mut found = Vec::new();
    for android_dir in sorted_subdirs(&makepad_dir) {
        let Some(name) = android_dir.file_name().and_then(|s| s.to_str()) else { continue };
        if !name.starts_with("android_") {
            continue;
        }
        for ndk_ver in sorted_subdirs(&android_dir.join("ndk")) {
            let prebuilt_root = ndk_ver.join("toolchains/llvm/prebuilt");
            for host_dir in sorted_subdirs(&prebuilt_root) {
                let clang_root = host_dir.join("lib/clang");
                for clang_ver in sorted_subdirs(&clang_root) {
                    let candidate = clang_ver.join("lib/linux").join(target_arch).join("libunwind.a");
                    if candidate.is_file() {
                        found.push(candidate);
                    }
                }
            }
        }
    }
    found.pop()
}

fn sorted_subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    dirs
}
