use std::env;

fn main() {
    println!("cargo:rerun-if-changed=linker/stage1.ld");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none")
        && env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64")
    {
        let dir = env::var("CARGO_MANIFEST_DIR").unwrap();
        println!("cargo:rustc-link-arg-bins=-T{dir}/linker/stage1.ld");
        println!("cargo:rustc-link-arg-bins=--no-eh-frame-hdr");
    }
}
