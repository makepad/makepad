//! Stack space available to generated code on the thread making this call.
use relax_backend::{rir, standalone::Emitted};

pub const MAX_JIT_FRAME_BYTES: u32 = 4096;
pub(crate) const MIN_COMPILE_STACK_BYTES: u64 = 128 * 1024;
const MAX_JIT_NATIVE_STACK: usize = 1024 * 1024;
// Keep the emergency reserve even when a nested helper needs a full Rust call frame.
pub(crate) const MIN_HELPER_HEADROOM: u64 = if cfg!(debug_assertions) { 256 * 1024 } else { 192 * 1024 };

pub fn emitted_frame_bytes(emitted: &Emitted) -> Option<u32> {
    frame_bytes(emitted.code.bytes())
}

pub(crate) fn frame_bytes(bytes: &[u8]) -> Option<u32> {
    let info = rir::split_unwind_info(bytes).host?;
    let staged = info.staged.iter().map(|&(_, bytes)| bytes).max().unwrap_or(0);
    Some((info.sp_off.checked_add(16)?.checked_add(staged)?.checked_add(15)? & !15).max(16))
}

#[cfg(target_os = "macos")]
fn bounds() -> Option<(usize, usize)> {
    use std::ffi::c_void;
    extern "C" {
        fn pthread_self() -> *mut c_void;
        fn pthread_get_stackaddr_np(thread: *mut c_void) -> *mut c_void;
        fn pthread_get_stacksize_np(thread: *mut c_void) -> usize;
    }
    // SAFETY: all three queries concern this live thread and transfer no ownership.
    unsafe {
        let thread = pthread_self();
        let high = pthread_get_stackaddr_np(thread) as usize;
        Some((high.checked_sub(pthread_get_stacksize_np(thread))?, high))
    }
}

#[cfg(windows)]
fn bounds() -> Option<(usize, usize)> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadStackLimits(low: *mut usize, high: *mut usize);
    }
    let (mut low, mut high) = (0, 0);
    // SAFETY: both out-pointers point to aligned, writable ULONG_PTR values.
    unsafe {
        GetCurrentThreadStackLimits(&mut low, &mut high);
    }
    Some((low, high))
}

#[cfg(all(any(target_os = "linux", target_os = "android"), target_pointer_width = "64"))]
fn bounds() -> Option<(usize, usize)> {
    use std::ffi::c_void;
    extern "C" {
        fn pthread_self() -> usize;
        fn pthread_getattr_np(thread: usize, attr: *mut c_void) -> i32;
        fn pthread_attr_getstack(attr: *const c_void, addr: *mut *mut c_void, size: *mut usize) -> i32;
        fn pthread_attr_destroy(attr: *mut c_void) -> i32;
    }
    // 128 bytes, pointer-aligned, accommodates the 64-bit glibc, musl and bionic pthread_attr_t.
    let mut storage = [0u64; 16];
    let attr = storage.as_mut_ptr().cast();
    let (mut addr, mut size) = (std::ptr::null_mut(), 0);
    // SAFETY: pthread_getattr_np initializes the opaque object on success. The following
    // calls only read its attributes and destroy it once, while its storage is still live.
    unsafe {
        if pthread_getattr_np(pthread_self(), attr) != 0 {
            return None;
        }
        let status = pthread_attr_getstack(attr, &mut addr, &mut size);
        pthread_attr_destroy(attr);
        if status != 0 {
            return None;
        }
    }
    let low = addr as usize;
    Some((low, low.checked_add(size)?))
}

#[cfg(not(any(
    target_os = "macos",
    windows,
    all(any(target_os = "linux", target_os = "android"), target_pointer_width = "64")
)))]
fn bounds() -> Option<(usize, usize)> {
    None
}

pub(crate) fn current_native_stack_budget() -> u64 {
    thread_local! { static BOUNDS: Option<(usize, usize)> = bounds(); }
    let marker = 0usize;
    let sp = std::hint::black_box(&marker as *const usize) as usize;
    let Some((low, high)) = BOUNDS.with(|b| *b) else { return 0 };
    if low == 0 || sp <= low || sp > high {
        return 0;
    }
    (sp - low).saturating_sub(MIN_HELPER_HEADROOM as usize).min(MAX_JIT_NATIVE_STACK) as u64
}
