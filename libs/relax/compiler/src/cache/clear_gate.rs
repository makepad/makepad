//! What a clear of the compile cache and the work on that cache know of each other. A clear starts
//! only while none of this work runs, and none of it begins before the clear is over.
//! The work: a program's demand compiles and links, and the startup orders kept for later launches.

use std::sync::atomic::{AtomicU32, Ordering};

const CLEARING: u32 = 1 << 31;

/// `CLEARING`, or how much work runs.
pub struct ClearGate(AtomicU32);

static GATE: ClearGate = ClearGate::new();

/// The process's gate: it has one compile cache to clear.
pub fn clear_gate() -> &'static ClearGate { &GATE }

/// No thread of the run that ended works on the cache any more (`run_end`).
pub(crate) unsafe fn reset_statics() { relax_session::reset_static(&GATE, ClearGate::new()); }

impl ClearGate {
    const fn new() -> Self { Self(AtomicU32::new(0)) }

    /// Starts a clear. None beside another one, or while work runs.
    pub fn begin_clear(&self) -> Option<Clearing<'_>> {
        self.0.compare_exchange(0, CLEARING, Ordering::AcqRel, Ordering::Relaxed).ok().map(|_| Clearing(self))
    }

    /// Lets work in. None while a clear runs.
    pub(crate) fn try_work(&self) -> Option<CacheWork<'_>> {
        self.0.try_update(Ordering::AcqRel, Ordering::Acquire, |s| (s != CLEARING).then(|| s + 1)).ok().map(|_| CacheWork(self))
    }

    /// Lets work in, after the clear that runs. None: `stopped` while it waited. The caller holds
    /// nothing a clear needs: not the owner, no lock of the compiler.
    pub(crate) fn work(&self, stopped: impl Fn() -> bool) -> Option<CacheWork<'_>> {
        loop {
            if let Some(work) = self.try_work() { return Some(work); }
            if stopped() { return None; }
            crate::jit::job_sleep(std::time::Duration::from_millis(1));
        }
    }
}

/// Work on the cache under way ([`ClearGate::work`]): no clear starts while it lives.
#[must_use]
pub(crate) struct CacheWork<'a>(&'a ClearGate);

impl Drop for CacheWork<'_> {
    fn drop(&mut self) { self.0.0.fetch_sub(1, Ordering::Release); }
}

/// A clear under way ([`ClearGate::begin_clear`]): no work begins while it lives.
#[must_use]
pub struct Clearing<'a>(&'a ClearGate);

impl Drop for Clearing<'_> {
    fn drop(&mut self) { self.0.0.store(0, Ordering::Release); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clear_and_work_on_the_cache_exclude_each_other() {
        let gate = ClearGate::new();
        let (one, two) = (gate.try_work().unwrap(), gate.work(|| true).unwrap());
        drop(one);
        assert!(gate.begin_clear().is_none(), "one still works");
        drop(two);
        let clear = gate.begin_clear().unwrap();
        assert!(gate.begin_clear().is_none() && gate.try_work().is_none() && gate.work(|| true).is_none());
        drop(clear);
        assert!(gate.try_work().is_some());

        // Whoever comes first: never both.
        let (clearing, working) = (AtomicU32::new(0), AtomicU32::new(0));
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| for _ in 0..2000 {
                    let _work = gate.work(|| false).unwrap();
                    working.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(clearing.load(Ordering::SeqCst), 0);
                    working.fetch_sub(1, Ordering::SeqCst);
                });
            }
            s.spawn(|| for _ in 0..2000 {
                let Some(_clear) = gate.begin_clear() else { continue };
                clearing.store(1, Ordering::SeqCst);
                assert_eq!(working.load(Ordering::SeqCst), 0);
                clearing.store(0, Ordering::SeqCst);
            });
        });
        assert!(gate.begin_clear().is_some(), "nothing is left behind");
    }
}
