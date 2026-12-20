//! Hands the linker the stage-1 layout (header pad, entry at 0x800, vectors at 0x1000, W^X 16 KiB loads),
//! and stops early when the build missed `.cargo/config.toml` (cargo reads config from the current
//! directory, not from `--manifest-path`).
use std::env;

fn main() {
    let dir = env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=linker/stage1.ld");
    let target = env::var("TARGET").unwrap_or_default();
    if env::var_os("CARGO_FEATURE_HOST_TEST").is_some() {
        if target == "aarch64-unknown-none" {
            panic!("host-test feature is for host unit tests only");
        }
        return;
    }
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    if target != "aarch64-unknown-none" || !flags.split('\x1f').any(|f| f == "relocation-model=pie") {
        panic!(
            "stage-1 builds for aarch64-unknown-none with -C relocation-model=pie (target {target:?}): \
             run `cargo build --release` inside {dir} so its .cargo/config.toml applies"
        );
    }
    println!("cargo:rustc-link-arg=-T{dir}/linker/stage1.ld");
    println!("cargo:rustc-link-arg=-znorelro");
    println!("cargo:rustc-link-arg=-zmax-page-size=0x4000");
    println!("cargo:rustc-link-arg=--no-eh-frame-hdr");
}
