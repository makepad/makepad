//! How far an app's own startup work has come: `done` of `total` steps (shaders, fonts, pages
//! prepared before its first frame), for a boot screen drawn outside the app. One packed atomic
//! word: no lock, no allocation, any thread may report.
//!
//! JIT code keeps statics of its own, so a loader that draws the boot screen (MakepadOS's
//! resident JIT) cannot read this copy. Each accepted report also goes to the loader symbol
//! `relax_boot_progress`, looked up once; a rustc build has no such symbol.
use std::sync::atomic::{AtomicU64, Ordering};

/// `done << 32 | total`; zero before the first report.
static STEPS: AtomicU64 = AtomicU64::new(0);

const fn pack(done: u32, total: u32) -> u64 {
    (done as u64) << 32 | total as u64
}

const fn unpack(word: u64) -> (u32, u32) {
    ((word >> 32) as u32, word as u32)
}

/// Starts a new count: `snapshot` reads `(0, 0)` until the next report.
pub fn reset() {
    STEPS.store(0, Ordering::Release);
    forward(0, 0);
}

/// `done` of `total` steps. `done` past `total` counts as `total`, a zero total says nothing,
/// and a report that shows less of the work done than the last one changes nothing: the count
/// never moves back.
pub fn report(done: u32, total: u32) {
    if total == 0 {
        return;
    }
    let done = done.min(total);
    let mut current = STEPS.load(Ordering::Acquire);
    loop {
        let (was_done, was_total) = unpack(current);
        if was_total != 0 && u64::from(done) * u64::from(was_total) < u64::from(was_done) * u64::from(total) {
            return;
        }
        match STEPS.compare_exchange_weak(current, pack(done, total), Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(now) => current = now,
        }
    }
    forward(done, total);
}

/// The last count, `(done, total)`; `(0, 0)` before any report.
pub fn snapshot() -> (u32, u32) {
    unpack(STEPS.load(Ordering::Acquire))
}

#[cfg(any(unix, windows))]
fn forward(done: u32, total: u32) {
    static HOOK: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let hook = *HOOK.get_or_init(|| crate::cx::relax_host_symbol(c"relax_boot_progress") as usize);
    if hook != 0 {
        // SAFETY: a loader registers this symbol as an `extern "C" fn(u32, u32)` for the
        // process lifetime.
        let hook = unsafe { std::mem::transmute::<usize, extern "C" fn(u32, u32)>(hook) };
        hook(done, total);
    }
}

#[cfg(not(any(unix, windows)))]
fn forward(_done: u32, _total: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_only_move_forward_clamp_and_reset() {
        reset();
        assert_eq!(snapshot(), (0, 0));
        report(3, 0);
        assert_eq!(snapshot(), (0, 0), "a zero total says nothing");
        report(2, 10);
        assert_eq!(snapshot(), (2, 10));
        report(1, 10);
        assert_eq!(snapshot(), (2, 10), "never moves back");
        report(3, 20);
        assert_eq!(snapshot(), (2, 10), "a larger total with less done is less");
        report(10, 40);
        assert_eq!(snapshot(), (10, 40), "an equal share takes the newer total");
        report(99, 40);
        assert_eq!(snapshot(), (40, 40), "done is clamped to the total");
        reset();
        assert_eq!(snapshot(), (0, 0));
        report(1, 3);
        assert_eq!(snapshot(), (1, 3), "a reset count starts over");
        reset();
    }
}
