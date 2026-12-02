use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

/// A named point in a target's run, e.g. `static PUSH: Stage = Stage("push");`.
/// Use one word. The campaign record reserves `-` for an exec that has reached no stage.
pub struct Stage(pub &'static str);

/// Marks the current stage and a target-chosen number, such as a frame index or byte offset.
/// This takes two relaxed stores. Only a campaign child samples them.
#[inline]
pub fn stage(at: &'static Stage, n: u64) {
    STAGE.store(ptr::from_ref(at).cast_mut(), Ordering::Relaxed);
    STAGE_N.store(n, Ordering::Relaxed);
}

/// The last named stage the engine saw in a hung exec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageReport {
    pub name: String,
    pub n: u64,
    /// Milliseconds since the engine first saw this stage and number. Sampling can make
    /// this up to one poll shorter than the time in the stage, never longer.
    pub for_ms: u64,
}

static STAGE: AtomicPtr<Stage> = AtomicPtr::new(ptr::null_mut());
static STAGE_N: AtomicU64 = AtomicU64::new(0);
#[cfg(unix)]
static EXEC: AtomicU64 = AtomicU64::new(0);

/// Publishes the new journaled exec after clearing the preceding exec's stage.
#[cfg(unix)]
pub(crate) fn begin(exec: u64) {
    STAGE.store(ptr::null_mut(), Ordering::Relaxed);
    STAGE_N.store(0, Ordering::Relaxed);
    EXEC.store(exec, Ordering::Release);
}

#[cfg(unix)]
pub(crate) fn sample() -> (u64, Option<&'static Stage>, u64) {
    // Acquiring the exec first also observes its clears, so a new exec cannot inherit a stage.
    let exec = EXEC.load(Ordering::Acquire);
    let at = STAGE.load(Ordering::Relaxed);
    let n = STAGE_N.load(Ordering::Relaxed);
    // SAFETY: every non-null pointer in STAGE came from the shared static reference in stage().
    (exec, unsafe { at.as_ref() }, n)
}
