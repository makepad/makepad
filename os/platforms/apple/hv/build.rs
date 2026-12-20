use std::env;

fn main() {
    let dir = env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=linker/hv.ld");
    let target = env::var("TARGET").unwrap_or_default();
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    if target != "aarch64-unknown-none" || !flags.split('\x1f').any(|f| f == "relocation-model=pie") {
        panic!(
            "apple_hv builds for aarch64-unknown-none with -C relocation-model=pie (target {target:?}): \
             run `cargo build --release` inside {dir} so its .cargo/config.toml applies"
        );
    }
    println!("cargo:rustc-link-arg=-T{dir}/linker/hv.ld");
    println!("cargo:rustc-link-arg=-znorelro");
    println!("cargo:rustc-link-arg=-zmax-page-size=0x4000");
    println!("cargo:rustc-link-arg=--no-eh-frame-hdr");
}
