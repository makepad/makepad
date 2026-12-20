//! Cooperative GPU scheduling at model boundaries. A paused worker keeps
//! its pipeline, latent tensors and RNG state on the original thread.
#![forbid(unsafe_code)]

use crate::backend::CancelToken;
use crate::error::AssetAiError;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Lower values have higher priority, matching the OS GPU scheduler.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum GpuClass {
    CompositorRt = 0,
    InteractiveUi = 1,
    RealtimeAi = 2,
    InteractiveAi = 3,
    BackgroundAi = 4,
    GuestVm = 5,
}

/// One consistent reading of the compositor's pacing policy. Times use
/// the host monotonic clock. The default is an idle desktop at full duty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacingSnapshot {
    pub ui_active_until_ns: u64,
    pub frame_period_us: u32,
    pub target_slice_us: u32,
    pub duty_permille: u32,
    pub flags: u32,
    pub last_ui_frame_us: u32,
}

impl Default for PacingSnapshot {
    fn default() -> Self {
        Self {
            ui_active_until_ns: 0,
            frame_period_us: 0,
            target_slice_us: 8000,
            duty_permille: 1000,
            flags: 0,
            last_ui_frame_us: 0,
        }
    }
}

#[derive(Debug, Default)]
pub struct PreemptGate {
    active: AtomicU32,
    resume_mu: Mutex<()>,
    resume_cv: Condvar,
    preempt_count: AtomicU64,
    total_pause_us: AtomicU64,
}

impl PreemptGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn acquire_realtime(&self) -> RealtimeGuard<'_> {
        self.active.fetch_add(1, Ordering::AcqRel);
        RealtimeGuard { gate: self }
    }

    #[inline]
    pub fn is_preempted(&self) -> bool {
        self.active.load(Ordering::Acquire) != 0
    }

    /// Number of worker pauses, counting each wait once across wakeups.
    pub fn preempt_count(&self) -> u64 {
        self.preempt_count.load(Ordering::Relaxed)
    }

    pub fn total_pause_us(&self) -> u64 {
        self.total_pause_us.load(Ordering::Relaxed)
    }

    pub(crate) fn wake_workers(&self) {
        self.resume_cv.notify_all();
    }

    #[cold]
    pub(crate) fn pause(&self, cancel: &CancelToken) -> Result<(), AssetAiError> {
        let mut lock = self.resume_mu.lock().unwrap();
        if !self.is_preempted() {
            return cancel.check();
        }
        let start = Instant::now();
        self.preempt_count.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        self.resume_cv.notify_all();
        // Neither the last guard nor cancellation takes the worker mutex.
        // Bound the lost-wakeup window between testing the flags and parking.
        while self.is_preempted() && !cancel.is_cancelled() {
            (lock, _) = self.resume_cv.wait_timeout(lock, Duration::from_millis(4)).unwrap();
        }
        self.total_pause_us.fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
        cancel.check()
    }
}

#[must_use = "keep the guard alive for the realtime GPU work"]
pub struct RealtimeGuard<'a> {
    gate: &'a PreemptGate,
}

impl Drop for RealtimeGuard<'_> {
    fn drop(&mut self) {
        if self.gate.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.gate.wake_workers();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{mpsc, Arc};

    const TIMEOUT: Duration = Duration::from_millis(500);

    pub(crate) fn wait_for_pause(gate: &PreemptGate) {
        let lock = gate.resume_mu.lock().unwrap();
        let (_lock, _) = gate.resume_cv.wait_timeout_while(lock, TIMEOUT, |_| gate.preempt_count() == 0).unwrap();
        assert_eq!(gate.preempt_count(), 1);
    }

    #[test]
    fn heavy_worker_pauses_at_step_boundary_and_resumes_after_realtime_guard_drops() {
        let gate = Arc::new(PreemptGate::new());
        let cancel = CancelToken::with_preempt_gate(gate.clone());
        let (tx, rx) = mpsc::channel();
        let first = gate.acquire_realtime();
        let second = gate.acquire_realtime();
        let worker = std::thread::spawn(move || {
            let mut state = 1;
            for step in 1..=3 {
                cancel.yield_if_preempted().unwrap();
                state = state * 10 + step;
            }
            tx.send(state).unwrap();
        });
        wait_for_pause(&gate);
        drop(first);
        assert!(gate.is_preempted());
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(second);
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), 1123);
        worker.join().unwrap();
        assert_eq!(gate.preempt_count(), 1);
        assert!(gate.total_pause_us() > 0);
    }

    #[test]
    fn paused_heavy_worker_unblocks_immediately_on_cancel() {
        let gate = Arc::new(PreemptGate::new());
        let cancel = CancelToken::with_preempt_gate(gate.clone());
        let token = cancel.clone();
        let _voice = gate.acquire_realtime();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || tx.send(token.yield_if_preempted()).unwrap());
        wait_for_pause(&gate);
        cancel.cancel();
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), Err(AssetAiError::Cancelled));
        assert!(gate.is_preempted());
        worker.join().unwrap();
    }
}
