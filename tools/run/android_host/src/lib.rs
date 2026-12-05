//! libmakepad.so owns Relax and the Android HAL. JNI is registered at load time;
//! the packed app compiles from source and runs its Cx HAL client on the boot thread.

pub mod boot;
#[cfg(all(target_os = "android", target_arch = "aarch64"))]
mod trampolines;
#[cfg(target_os = "android")]
mod jni;
// the same adapter the program registers (makepad-platform), for the host's own makepad-network
#[cfg(target_os = "android")]
#[path = "../../../../platform/src/os/hal/android_fleet.rs"]
mod android_fleet;
#[cfg(target_os = "android")]
mod devhub;
#[cfg(target_os = "android")]
mod deskhost;
#[cfg(target_os = "android")]
mod logcat;
#[cfg(target_os = "android")]
mod socket;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[no_mangle]
pub extern "C" fn makepad_linux_tls_cell(cell_fn: extern "C" fn() -> *mut u64) {
    relax_compiler::os::tls::register_tls_cell(cell_fn);
}

/// The APK's executable (libmakepad_exe.so, android_exe) calls this with its own arguments: Relax
/// running itself again, which is what every build script is.
#[no_mangle]
pub extern "C" fn makepad_cli_main(argc: std::ffi::c_int, argv: *const *const std::ffi::c_char) {
    let args: Vec<Vec<u8>> = (0..argc.max(0) as usize)
        .map(|i| unsafe { std::ffi::CStr::from_ptr(*argv.add(i)) }.to_bytes().to_vec())
        .collect();
    #[cfg(target_os = "android")]
    jni::name_host_library();
    relax_runner::start_host(&makepad_run::HOST);
    relax_runner::run_with_args(args);
}
