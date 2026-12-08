//! Hands the kernel binary's linker the script of the target architecture. The library
//! (`makepad_os_usb_class`) links nothing itself; its tests run on the host with the host's
//! linker defaults.
use std::env;

fn main() {
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let bare_metal = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "none");
    let dir = env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=linker/x86_64.ld");
    println!("cargo:rerun-if-changed=linker/aarch64.ld");
    if !bare_metal {
        return;
    }
    match arch.as_str() {
        "x86_64" => {
            println!("cargo:rustc-link-arg-bins=-T{dir}/linker/x86_64.ld");
            println!("cargo:rustc-link-arg-bins=-z");
            println!("cargo:rustc-link-arg-bins=max-page-size=0x1000");
            println!("cargo:rustc-link-arg-bins=--no-eh-frame-hdr");
        }
        "aarch64" => {
            println!("cargo:rustc-link-arg-bins=-T{dir}/linker/aarch64.ld");
            println!("cargo:rustc-link-arg-bins=--no-eh-frame-hdr");
        }
        _ => {}
    }
}
