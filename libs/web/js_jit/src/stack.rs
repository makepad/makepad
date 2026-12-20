//! Stack space available to generated code on the thread making this call.
use relax_backend::{rir, standalone::Emitted};

pub const MAX_JIT_FRAME_BYTES: u32 = 4096;
pub(crate) const MIN_COMPILE_STACK_BYTES: u64 = 128 * 1024;
const MAX_JIT_NATIVE_STACK: usize = 4 * 1024 * 1024;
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

fn bounds() -> Option<(usize, usize)> {
    if !cfg!(any(
        target_os = "macos",
        windows,
        all(any(target_os = "linux", target_os = "android"), target_pointer_width = "64")
    )) {
        return None;
    }
    let (low, high) = makepad_stack_budget::thread_stack_range();
    // Reject missing or saturated bounds before using the range for native calls.
    (low != 0 && low < high && high != usize::MAX).then_some((low, high))
}

pub(crate) fn current_stack_bounds() -> Option<(usize, usize)> {
    thread_local! { static BOUNDS: Option<(usize, usize)> = bounds(); }
    BOUNDS.with(|b| *b)
}

#[inline]
pub(crate) fn stack_budget(bounds: Option<(usize, usize)>) -> u64 {
    let marker = 0usize;
    let sp = std::hint::black_box(&marker as *const usize) as usize;
    let Some((low, high)) = bounds else { return 0 };
    if low == 0 || sp <= low || sp > high {
        return 0;
    }
    (sp - low).saturating_sub(MIN_HELPER_HEADROOM as usize).min(MAX_JIT_NATIVE_STACK) as u64
}

/// The lowest address a native callee's frame can start at: below it the frame fits with
/// what its helpers require, on this stack and above the VM's own `floor`.
pub(crate) fn callee_floor(bounds: Option<(usize, usize)>, floor: usize) -> usize {
    let Some((low, _)) = bounds else { return usize::MAX };
    let required = (u64::from(MAX_JIT_FRAME_BYTES) + MIN_HELPER_HEADROOM + MIN_COMPILE_STACK_BYTES) as usize;
    (low + MIN_HELPER_HEADROOM as usize).max(floor).saturating_add(required)
}

pub(crate) fn current_native_stack_budget() -> u64 {
    stack_budget(current_stack_bounds())
}
