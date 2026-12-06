//! Hands the linker the script of the target architecture.
use std::env;

fn main() {
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let dir = env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=linker/x86_64.ld");
    println!("cargo:rerun-if-changed=linker/aarch64.ld");
    match arch.as_str() {
        "x86_64" => {
            println!("cargo:rustc-link-arg=-T{dir}/linker/x86_64.ld");
            println!("cargo:rustc-link-arg=-z");
            println!("cargo:rustc-link-arg=max-page-size=0x1000");
            println!("cargo:rustc-link-arg=--no-eh-frame-hdr");
        }
        "aarch64" => {
            println!("cargo:rustc-link-arg=-T{dir}/linker/aarch64.ld");
            println!("cargo:rustc-link-arg=--no-eh-frame-hdr");
        }
        _ => {}
    }
}
