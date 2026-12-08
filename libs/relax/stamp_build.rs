// Shared source-stamp build script (../self_stamp.rs): part of the codegen identity.
#[path = "base/src/sha256.rs"]
#[allow(dead_code)]
mod sha256;
#[path = "self_stamp.rs"]
mod self_stamp;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../stamp_build.rs");
    println!("cargo:rerun-if-changed=../self_stamp.rs");
    self_stamp::write(&[]);
}
