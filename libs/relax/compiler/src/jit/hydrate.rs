//! Publication of the compiler front end to a running code-only unit.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[path = "obs.rs"]
pub(crate) mod obs;
pub use obs::{jit_obs, BootPath, Fallback, FallbackReason, HydrationObs, MemoryObs, ObsCounters, ObsDecision, ObsGroup, ObsIdentity, ObsSnapshot,
    ObsTiming, RejectionReason, SelectionReason};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HydrateState {
    Ready = 0,
    Deferred = 1,
    Hydrating = 2,
    Failed = 3,
}

impl HydrateState {
    pub(crate) fn from_byte(state: u8) -> Self {
        match state {
            0 => Self::Ready,
            1 => Self::Deferred,
            2 => Self::Hydrating,
            _ => Self::Failed,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HydrateSnapshot {
    pub state: HydrateState,
    pub permille: u16,
    pub urgent: bool,
    pub label_len: u8,
    pub label: [u8; 48],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HydrateDemand {
    Slot(u32),
    Host,
}

/// Owned by one hydrator. Abandoning a private decode must release every waiter.
pub struct PoolStage {
    pub(super) unit: Box<super::Unit>,
    pub(super) resolved: crate::cache::pool_bind::Resolved,
    pub(super) total: usize,
    pub(super) runtime: Option<crate::codedb::DemandRuntime>,
}

impl PoolStage {
    pub fn program(&self) -> &crate::program::Program { &self.unit.prog }
    pub(crate) fn staged(&self) -> &super::Unit { &self.unit }

    /// Selection loads the pinned source into the immutable registry and
    /// checks its digest, including for files outside the first demand.
    pub(crate) fn verify_sources(&self, paths: &[&str]) -> Result<(), String> {
        let runtime = self.runtime.as_ref().ok_or("missing CodeDB projection")?;
        let cancel = AtomicBool::new(false);
        for path in paths { runtime.selection(Some(path), Default::default(), &cancel)?; }
        Ok(())
    }
}

impl Drop for PoolStage {
    fn drop(&mut self) {
        if self.unit.hydrate.fail("pool hydration cancelled".into()) { jit_obs().inc_cancelled(1); }
    }
}

/// The frontend's restore, from leaving Deferred to its end. Store upkeep waits for it.
struct Restore { since: Instant, _upkeep: crate::cache::UpkeepHold }

impl Drop for Restore {
    fn drop(&mut self) { jit_obs().record_timing_ms(ObsTiming::Hydrate, self.since.elapsed().as_secs_f64() * 1e3); }
}

pub struct HydrateGate {
    pub(super) state: Arc<AtomicU8>,
    permille: AtomicU16,
    demand: OnceLock<HydrateDemand>,
    edits: OnceLock<Vec<(String, Arc<[u8]>)>>,
    pub(super) runtime: OnceLock<crate::codedb::DemandRuntime>,
    label: Mutex<(u8, [u8; 48])>,
    on_worker_start: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    on_urgent: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    // Serializes transitions, HUD publication and the condition-variable predicate.
    mu: Mutex<Option<String>>,
    cv: Condvar,
    // Only attach and cancellation exclude a cold hit. A passive waiter
    // reacquiring mu must never turn a valid publication into a miss.
    publication: Mutex<()>,
    restore: Mutex<Option<Restore>>,
    /// Slots `0..` whose names the running unit published before the restore.
    named_slots: AtomicU32,
    /// The start settled: restored bodies below their last tier count without the front.
    counts_restored: AtomicBool,
    /// A counted body ran hot without the front. Program threads only store it.
    hot: AtomicBool,
    pub(crate) pool: OnceLock<Arc<crate::cache::pool_bind::Bridge>>,
}

impl HydrateGate {
    fn new(state: HydrateState) -> Self {
        Self {
            state: Arc::new(AtomicU8::new(state as u8)),
            permille: AtomicU16::new(0),
            demand: OnceLock::new(),
            edits: OnceLock::new(),
            runtime: OnceLock::new(),
            label: Mutex::new((0, [0; 48])),
            on_worker_start: Mutex::new(None),
            on_urgent: Mutex::new(None),
            mu: Mutex::new(None),
            cv: Condvar::new(),
            publication: Mutex::new(()),
            restore: Mutex::new(None),
            named_slots: AtomicU32::new(0),
            counts_restored: AtomicBool::new(false),
            hot: AtomicBool::new(false),
            pool: OnceLock::new(),
        }
    }

    pub fn ready() -> Self { Self::new(HydrateState::Ready) }

    pub fn deferred() -> Self {
        let gate = Self::new(HydrateState::Deferred);
        gate.publish();
        gate
    }

    #[inline]
    pub fn is_ready(&self) -> bool {
        self.state.load(Ordering::Acquire) == HydrateState::Ready as u8
    }

    pub fn state(&self) -> HydrateState {
        HydrateState::from_byte(self.state.load(Ordering::Acquire))
    }

    pub(crate) fn request_edit(&self, edits: Vec<(String, Arc<[u8]>)>) {
        let _ = self.edits.set(edits);
        self.request(HydrateDemand::Host);
    }

    pub(crate) fn edits(&self) -> &[(String, Arc<[u8]>)] {
        self.edits.get().map_or(&[], Vec::as_slice)
    }

    pub fn first_demand(&self) -> Option<HydrateDemand> { self.demand.get().copied() }

    pub fn is_urgent(&self) -> bool { self.first_demand().is_some() }

    fn snapshot_locked(&self) -> HydrateSnapshot {
        let (label_len, label) = *self.label.lock().unwrap_or_else(|e| e.into_inner());
        HydrateSnapshot { state: self.state(), permille: self.permille.load(Ordering::Relaxed),
            urgent: self.is_urgent(), label_len, label }
    }

    pub fn snapshot(&self) -> HydrateSnapshot {
        let _guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.snapshot_locked()
    }

    fn publish(&self) { crate::postframe::publish_hydrate(self.snapshot_locked()); }

    pub fn set_on_worker_start(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.on_worker_start.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    pub(crate) fn worker_hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        if self.is_ready() { return None; }
        self.on_worker_start.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_on_urgent(&self, hook: Box<dyn Fn() + Send + Sync>) {
        let mut saved = self.on_urgent.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(self.state(), HydrateState::Ready | HydrateState::Failed) { return; }
        if self.is_urgent() {
            drop(saved);
            hook();
        } else {
            *saved = Some(hook);
        }
    }

    pub(super) fn set_named_slots(&self, slots: usize) { self.named_slots.store(slots as u32, Ordering::Relaxed); }

    pub(super) fn named_slots(&self) -> u32 { self.named_slots.load(Ordering::Relaxed) }

    pub(super) fn count_restored(&self) { self.counts_restored.store(true, Ordering::Relaxed); }

    /// Restored and later linked bodies arm their counters before the front attaches.
    pub(super) fn counts_restored(&self) -> bool { self.counts_restored.load(Ordering::Relaxed) }

    /// Rule I-CALL: a hot body records its demand and runs on. The monitor asks for the front.
    pub(super) fn note_hot(&self) {
        if !self.hot.load(Ordering::Relaxed) { self.hot.store(true, Ordering::Relaxed); }
    }

    /// The monitor's turn: a hot body's O3 build needs the front. One request per run.
    pub fn request_if_hot(&self) -> bool {
        if !self.hot.load(Ordering::Relaxed) || !self.hot.swap(false, Ordering::Relaxed) || self.is_urgent() { return false; }
        self.request(HydrateDemand::Host);
        true
    }

    /// The caller holds `mu` and is about to leave Deferred.
    fn begin_restore(&self) {
        if self.state() != HydrateState::Deferred { return; }
        if self.pool.get().is_some() { jit_obs().set_boot_path(BootPath::PoolV2); }
        jit_obs().inc_frontend_starts(1);
        *self.restore.lock().unwrap_or_else(|e| e.into_inner()) = Some(Restore { since: Instant::now(), _upkeep: crate::cache::UpkeepHold::new() });
    }

    fn end_restore(&self) {
        let restore = self.restore.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(restore);
    }

    pub fn set_progress(&self, permille: u16, text: &str) {
        let _guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(self.state(), HydrateState::Failed | HydrateState::Ready) { return; }
        self.begin_restore();
        let mut n = text.len().min(48);
        while !text.is_char_boundary(n) { n -= 1; }
        let mut label = [0; 48];
        label[..n].copy_from_slice(&text.as_bytes()[..n]);
        *self.label.lock().unwrap_or_else(|e| e.into_inner()) = (n as u8, label);
        self.permille.store(permille.min(1000), Ordering::Relaxed);
        self.state.store(HydrateState::Hydrating as u8, Ordering::Release);
        self.publish();
    }

    pub fn mark_ready(&self) {
        if self.pool.get().is_none() { let _ = self.finish(|| Ok(())); }
    }

    pub(crate) fn runtime_missing(&self) -> bool { self.runtime.get().is_none() }

    pub fn pool_bridge(&self) -> Option<&Arc<crate::cache::pool_bind::Bridge>> { self.pool.get() }

    // Only the owner commits code. Never queue a cold hit behind an attach or cancellation.
    pub(crate) fn try_publish(&self, publish: impl FnOnce() -> bool) -> bool {
        let Ok(_guard) = self.publication.try_lock() else { return false };
        self.state() != HydrateState::Failed && publish()
    }

    // Cancellation and Ready have the same linearization point. The final owner operation
    // must not wait for the hydrator, invoke demand hooks or re-enter this gate.
    pub(super) fn finish(&self, commit: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        let publication = self.publication.lock().unwrap_or_else(|e| e.into_inner());
        match self.state() {
            HydrateState::Failed => return Err(guard.clone().unwrap_or_default()),
            HydrateState::Ready => return Err("front already attached".into()),
            _ => { self.begin_restore(); commit()? }
        }
        self.permille.store(1000, Ordering::Relaxed);
        self.state.store(HydrateState::Ready as u8, Ordering::Release);
        drop(publication);
        self.publish();
        self.cv.notify_all();
        drop(guard);
        jit_obs().inc_frontend_completions(1);
        self.end_restore();
        let hook = self.on_urgent.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(hook);
        Ok(())
    }

    pub fn mark_failed(&self, message: String) { self.fail(message); }

    /// False: it had ended already.
    fn fail(&self, message: String) -> bool {
        let mut error = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(self.state(), HydrateState::Ready | HydrateState::Failed) { return false; }
        let publication = self.publication.lock().unwrap_or_else(|e| e.into_inner());
        *error = Some(message);
        self.state.store(HydrateState::Failed as u8, Ordering::Release);
        drop(publication);
        self.publish();
        self.cv.notify_all();
        drop(error);
        jit_obs().inc_frontend_failures(1);
        self.end_restore();
        let hook = self.on_urgent.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(hook);
        true
    }

    pub fn failure_message(&self) -> Option<String> {
        self.mu.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(super) fn wait(&self, shutdown: impl Fn() -> bool) -> Result<(), String> {
        let mut error = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if shutdown() { return Err("hydration unavailable during shutdown".into()); }
            match self.state() {
                HydrateState::Ready => return Ok(()),
                HydrateState::Failed => return Err(error.clone().unwrap_or_else(|| "hydration failed".into())),
                _ => error = self.cv.wait_timeout(error, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0,
            }
        }
    }

    pub fn wait_ready_for_compile(&self, main: bool, shutdown: impl Fn() -> bool) -> Result<(), String> {
        self.wait_for_demand(HydrateDemand::Host, main, shutdown)
    }

    /// Signal a miss without waiting on the program owner.
    pub fn request(&self, demand: HydrateDemand) {
        if let Some((true, _)) = self.record_demand(demand) { self.wake_urgent(); }
    }

    fn wake_urgent(&self) {
        let hook = self.on_urgent.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(hook) = hook { hook(); }
    }

    fn record_demand(&self, demand: HydrateDemand) -> Option<(bool, HydrateSnapshot)> {
        let _guard = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(self.state(), HydrateState::Ready | HydrateState::Failed) { return None; }
        jit_obs().inc_frontend_requests(1);
        match demand {
            HydrateDemand::Slot(slot) => jit_obs().record_fallback(Some(slot), FallbackReason::ColdSlot),
            HydrateDemand::Host => jit_obs().record_fallback(None, FallbackReason::HostRequest),
        }
        let first = self.demand.set(demand).is_ok();
        if first { self.publish(); }
        Some((first, self.snapshot_locked()))
    }

    pub(super) fn wait_for_demand(&self, demand: HydrateDemand, main: bool, shutdown: impl Fn() -> bool) -> Result<(), String> {
        if shutdown() { return Err("hydration unavailable during shutdown".into()); }
        let Some((first, snap)) = self.record_demand(demand) else { return self.wait(shutdown) };
        struct UiWait(Instant);
        impl Drop for UiWait {
            fn drop(&mut self) {
                crate::postframe::ui_wait_end();
                jit_obs().record_timing_ms(ObsTiming::WorstStall, self.0.elapsed().as_secs_f64() * 1e3);
            }
        }
        let _ui = main.then(|| {
            crate::postframe::ui_wait_begin();
            jit_obs().inc_ui_blocking_waits(1);
            let wait = UiWait(Instant::now());
            let text = std::str::from_utf8(&snap.label[..snap.label_len as usize]).unwrap_or("");
            (wait, crate::postframe::ActiveLabelGuard::enter(3, if text.is_empty() { "Loading JIT" } else { text }))
        });
        if first { self.wake_urgent(); }
        self.wait(shutdown)
    }
}
