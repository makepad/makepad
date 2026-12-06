//! makepad-jit's link: a static, non-relocatable executable under linker/jit_{x86_64,aarch64}.ld
//! with no C library. std's and the libc crate's `-l` lines are answered by empty archives written
//! here; every C symbol comes from makepad-os-std-shim, and the unwinder from a local static
//! `libgcc_eh.a` or `libunwind.a` (nothing is downloaded).
//!
//! Building on Linux x86-64:
//!   cargo build --release --target x86_64-unknown-linux-gnu
//!
//! Cross-building for Linux aarch64 using rustc's sysroot `rust-lld` (e.g. from macOS):
//!   HOST=$(rustc -vV | awk '/^host:/{print $2}')
//!   LLD="$(rustc --print sysroot)/lib/rustlib/$HOST/bin/rust-lld"
//!   CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$LLD" \
//!     cargo --config 'target.aarch64-unknown-linux-gnu.rustflags=["-C","target-cpu=generic","-C","relocation-model=static","-C","linker-flavor=ld.lld","-Z","allow-features=","--cfg","makepad_os"]' \
//!     build --release --target aarch64-unknown-linux-gnu
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=linker/jit_x86_64.ld");
    println!("cargo:rerun-if-changed=linker/jit_aarch64.ld");
    println!("cargo:rerun-if-env-changed=MAKEPADOS_ARM64_UNWIND");
    println!("cargo:rerun-if-env-changed=CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_os != "linux" || !matches!(target_arch.as_str(), "x86_64" | "aarch64") {
        panic!("makepad-jit builds only for x86_64-unknown-linux-gnu or aarch64-unknown-linux-gnu (got {target_arch}-{target_os})");
    }

    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    if target_arch == "x86_64" {
        // An archive with no members: the 8-byte magic alone.
        for lib in ["c", "m", "rt", "pthread", "dl", "util", "gcc_s"] {
            std::fs::write(out.join(format!("lib{lib}.a")), b"!<arch>\n").expect("write an empty archive");
        }
        println!("cargo:rustc-link-search=native={}", out.display());

        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
        let found = Command::new(&cc).arg("-print-file-name=libgcc_eh.a").output().unwrap_or_else(|e| panic!("cannot run {cc}: {e}"));
        let gcc_eh = String::from_utf8_lossy(&found.stdout).trim().to_string();
        // A compiler without the file prints the bare name back.
        if !found.status.success() || !gcc_eh.contains('/') || !PathBuf::from(&gcc_eh).is_file() {
            panic!("{cc} has no static libgcc_eh.a (it answered {gcc_eh:?}); makepad-jit's unwinder comes from it");
        }
        for arg in ["-nostdlib", "-nostartfiles", "-static", "-no-pie", "-Wl,--eh-frame-hdr", "-Wl,-z,noexecstack", "-Wl,--error-limit=0"] {
            println!("cargo:rustc-link-arg-bins={arg}");
        }
        println!("cargo:rustc-link-arg-bins=-Wl,-T,{}", dir.join("linker/jit_x86_64.ld").display());
        println!("cargo:rustc-link-arg-bins={gcc_eh}");
        return;
    }

    // aarch64-unknown-linux-gnu
    for lib in ["c", "m", "rt", "pthread", "dl", "util", "gcc_s", "unwind"] {
        std::fs::write(out.join(format!("lib{lib}.a")), b"!<arch>\n").expect("write an empty archive");
    }
    println!("cargo:rustc-link-search=native={}", out.display());

    let unwind_a = find_arm64_unwind().expect(
        "no static aarch64 unwind archive found; set MAKEPADOS_ARM64_UNWIND, provide an aarch64 CC with libgcc_eh.a, or install a local Makepad Android NDK under $HOME/.makepad",
    );
    let ld_script = dir.join("linker/jit_aarch64.ld");

    let linker = std::env::var("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER").unwrap_or_default();
    let encoded_flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let direct_lld = linker_is_lld(&linker) || encoded_flags.contains("linker-flavor=ld.lld") || (linker.is_empty() && cfg!(target_os = "macos"));

    if direct_lld {
        for arg in ["-static", "--eh-frame-hdr", "-z", "noexecstack", "--error-limit=0"] {
            println!("cargo:rustc-link-arg-bins={arg}");
        }
        println!("cargo:rustc-link-arg-bins=-T{}", ld_script.display());
        println!("cargo:rustc-link-arg-bins={}", unwind_a.display());
    } else {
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

fn find_arm64_unwind() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("MAKEPADOS_ARM64_UNWIND") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }

    let cc_candidates: Vec<String> = match std::env::var("CC") {
        Ok(cc) if !cc.is_empty() => vec![cc],
        _ if cfg!(all(target_os = "linux", target_arch = "aarch64")) => vec!["cc".to_string()],
        _ => vec!["aarch64-linux-gnu-gcc".to_string()],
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

    // Discover Clang's static aarch64 libunwind.a under $HOME/.makepad/android_*/ndk/...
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
                    let candidate = clang_ver.join("lib/linux/aarch64/libunwind.a");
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
