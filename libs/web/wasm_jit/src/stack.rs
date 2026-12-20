//! Stack space available to generated code on the thread making this call.
use relax_backend::{rir, standalone::Emitted};

pub const MAX_JIT_SLOTS: usize = 512;
pub const MAX_JIT_FRAME_BYTES: u32 = 4096;
pub(crate) const MIN_COMPILE_STACK_BYTES: u64 = 128 * 1024;
const MAX_JIT_NATIVE_STACK: usize = 1024 * 1024;
const HELPER_HEADROOM: usize = if cfg!(debug_assertions) { 256 * 1024 } else { 192 * 1024 };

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

pub(crate) fn current_native_stack_budget() -> u64 {
    thread_local! { static BOUNDS: Option<(usize, usize)> = bounds(); }
    let marker = 0usize;
    let sp = std::hint::black_box(&marker as *const usize) as usize;
    let Some((low, high)) = BOUNDS.with(|b| *b) else { return 0 };
    if low == 0 || sp <= low || sp > high {
        return 0;
    }
    (sp - low).saturating_sub(HELPER_HEADROOM).min(MAX_JIT_NATIVE_STACK) as u64
}
