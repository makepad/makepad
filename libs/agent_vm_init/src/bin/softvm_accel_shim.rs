//! `softvm-accel-shim`: `rg`, `grep -r` and `find` in the arm64 soft VM,
//! run by the host's `softvm.accel` over the workspace overlay, or by the
//! real `/usr/bin/<tool>` whenever the host cannot reproduce the run exactly.
//! Installed as links named `rg`, `grep` and `find` in `/usr/local/bin`.
//! The logic lives in `makepad_agent_vm_init::accel_shim`.

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() {
    makepad_agent_vm_init::accel_shim::shim_main(std::env::args_os().collect())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {
    eprintln!("softvm-accel-shim: Linux guests only");
    std::process::exit(2);
}
