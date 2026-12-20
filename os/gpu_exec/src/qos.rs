//! Per-adapter priority arbiter. It only advises: a submitter asks at a step boundary whether
//! to pause and how long its next slice may run. Atomics only, shared by reference.

use crate::topology::{GpuId, MAX_GPUS};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// Ordered from the highest priority to the lowest: a smaller class outranks a larger one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GpuClass {
    CompositorRt,
    InteractiveUi,
    RealtimeAi,
    InteractiveAi,
    BackgroundAi,
    GuestVm,
}

impl GpuClass {
    pub const COUNT: usize = 6;

    /// Most submissions of this class in flight on one adapter. `None` is never limited.
    pub const fn in_flight_limit(self) -> Option<u32> {
        match self {
            Self::CompositorRt | Self::InteractiveUi => None,
            Self::RealtimeAi => Some(4),
            Self::InteractiveAi => Some(2),
            Self::BackgroundAi | Self::GuestVm => Some(1),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuQosConfig {
    /// Slice budget per class while the adapter's compositor is in motion.
    pub motion_slice_ns: [u64; GpuClass::COUNT],
    /// Slice budget per class otherwise.
    pub idle_slice_ns: [u64; GpuClass::COUNT],
    /// How long one motion stamp lasts.
    pub motion_window_ns: u64,
    /// How long before a compositor deadline lower classes hold back.
    pub deadline_guard_ns: u64,
    /// A class held back by realtime AI for this long gets one step through.
    pub starvation_floor_ns: u64,
}

impl Default for GpuQosConfig {
    fn default() -> Self {
        Self {
            motion_slice_ns: [4_000_000, 2_000_000, 1_500_000, 2_000_000, 750_000, 750_000],
            idle_slice_ns: [8_000_000; GpuClass::COUNT],
            motion_window_ns: 250_000_000,
            deadline_guard_ns: 1_500_000,
            starvation_floor_ns: 2_000_000_000,
        }
    }
}

#[derive(Debug, Default)]
pub struct GpuQosArbiter {
    config: GpuQosConfig,
    motion_until_ns: AtomicU64,
    deadline_ns: AtomicU64,
    active: [AtomicU32; GpuClass::COUNT],
    last_begin_ns: [AtomicU64; GpuClass::COUNT],
    realtime_since_ns: AtomicU64,
    ai_yield_count: AtomicU32,
    compositor_miss_count: AtomicU32,
}

#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
impl GpuQosArbiter {
    pub fn new(config: GpuQosConfig) -> Self {
        Self {
            config,
            motion_until_ns: AtomicU64::new(0),
            deadline_ns: AtomicU64::new(0),
            active: [
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
            ],
            last_begin_ns: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            realtime_since_ns: AtomicU64::new(0),
            ai_yield_count: AtomicU32::new(0),
            compositor_miss_count: AtomicU32::new(0),
        }
    }

    /// The compositor on this adapter is animating, dragging or scrolling.
    pub fn compositor_motion(&self, now_ns: u64) {
        self.motion_until_ns.fetch_max(now_ns.saturating_add(self.config.motion_window_ns), Relaxed);
    }

    /// The next instant a compositor frame on this adapter must be done by.
    pub fn compositor_deadline(&self, deadline_ns: u64) {
        self.deadline_ns.store(deadline_ns, Relaxed);
    }

    /// Takes over what a compositor in another process published: how long its UI counts as
    /// moving and when its next frame is due (0: unknown). A motion stamp further out than one
    /// window is left over from another boot and is ignored.
    pub fn sync_from_pacing_snapshot(&self, now_ns: u64, ui_active_until_ns: u64, next_deadline_ns: u64) {
        let left = ui_active_until_ns.saturating_sub(now_ns);
        if left != 0 && left <= self.config.motion_window_ns {
            self.motion_until_ns.fetch_max(ui_active_until_ns, Relaxed);
        }
        if next_deadline_ns != 0 {
            self.compositor_deadline(next_deadline_ns);
        }
    }

    /// The compositor's frame finished at `done_ns`; late against its deadline counts a miss.
    pub fn compositor_frame_done(&self, done_ns: u64) {
        let deadline = self.deadline_ns.load(Relaxed);
        if deadline != 0 && done_ns > deadline {
            self.compositor_miss_count.fetch_add(1, Relaxed);
        }
    }

    /// Times AI or guest work was told to pause.
    pub fn ai_yield_count(&self) -> u32 {
        self.ai_yield_count.load(Relaxed)
    }

    /// Compositor frames that were refused admission or finished late.
    pub fn compositor_miss_count(&self) -> u32 {
        self.compositor_miss_count.load(Relaxed)
    }

    pub fn motion_active(&self, now_ns: u64) -> bool {
        now_ns < self.motion_until_ns.load(Relaxed)
    }

    /// Work of `class` entered the adapter's queue. Pair with [`Self::end`].
    pub fn begin(&self, class: GpuClass, now_ns: u64) {
        let before = self.active[class as usize].fetch_add(1, Relaxed);
        self.began(class, before, now_ns);
    }

    /// [`Self::begin`] under the class's admission policy. `false` takes no credit:
    /// the submitter keeps its work and retries, so nothing waits.
    #[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "lock-free CAS retry: a failed exchange means another submitter made progress"))]
    pub fn try_begin(&self, class: GpuClass, now_ns: u64) -> bool {
        if self.should_yield(class, now_ns) {
            return false;
        }
        let Some(limit) = class.in_flight_limit() else {
            self.begin(class, now_ns);
            return true;
        };
        let slot = &self.active[class as usize];
        let mut cur = slot.load(Relaxed);
        while cur < limit {
            match slot.compare_exchange_weak(cur, cur + 1, Relaxed, Relaxed) {
                Ok(_) => {
                    self.began(class, cur, now_ns);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
        false
    }

    fn began(&self, class: GpuClass, before: u32, now_ns: u64) {
        self.last_begin_ns[class as usize].store(now_ns, Relaxed);
        if before == 0 && matches!(class, GpuClass::RealtimeAi) {
            self.realtime_since_ns.store(now_ns, Relaxed);
        }
    }

    #[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "lock-free CAS retry: a failed exchange means another submitter made progress"))]
    pub fn end(&self, class: GpuClass) {
        // An unpaired end leaves the count at zero.
        let slot = &self.active[class as usize];
        let mut cur = slot.load(Relaxed);
        while let Some(next) = cur.checked_sub(1) {
            match slot.compare_exchange_weak(cur, next, Relaxed, Relaxed) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn is_active(&self, class: GpuClass) -> bool {
        self.active[class as usize].load(Relaxed) != 0
    }

    /// Whether `class` should pause at its next step boundary.
    pub fn should_yield(&self, class: GpuClass, now_ns: u64) -> bool {
        let pause = self.must_pause(class, now_ns);
        if pause && (class as usize) >= (GpuClass::RealtimeAi as usize) {
            self.ai_yield_count.fetch_add(1, Relaxed);
        }
        pause
    }

    fn must_pause(&self, class: GpuClass, now_ns: u64) -> bool {
        // Realtime AI has its own latency target and runs through the compositor's deadline.
        if matches!(class, GpuClass::CompositorRt | GpuClass::RealtimeAi) {
            return false;
        }
        let deadline = self.deadline_ns.load(Relaxed);
        if now_ns < deadline && deadline - now_ns <= self.config.deadline_guard_ns {
            return true;
        }
        if (class as usize) < (GpuClass::RealtimeAi as usize) || !self.is_active(GpuClass::RealtimeAi) {
            return false;
        }
        let waiting_since = self.realtime_since_ns.load(Relaxed)
            .max(self.last_begin_ns[class as usize].load(Relaxed));
        now_ns.saturating_sub(waiting_since) < self.config.starvation_floor_ns
    }

    pub fn recommended_slice_ns(&self, class: GpuClass, now_ns: u64) -> u64 {
        let slices = if self.motion_active(now_ns) {
            &self.config.motion_slice_ns
        } else {
            &self.config.idle_slice_ns
        };
        slices[class as usize]
    }
}

/// One arbiter per adapter, so one adapter's compositor never throttles another's work.
#[derive(Debug, Default)]
pub struct MultiGpuQosArbiter {
    gpus: [GpuQosArbiter; MAX_GPUS],
}

#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
impl MultiGpuQosArbiter {
    pub fn new(config: GpuQosConfig) -> Self {
        Self {
            gpus: [
                GpuQosArbiter::new(config),
                GpuQosArbiter::new(config),
                GpuQosArbiter::new(config),
                GpuQosArbiter::new(config),
                GpuQosArbiter::new(config),
                GpuQosArbiter::new(config),
                GpuQosArbiter::new(config),
                GpuQosArbiter::new(config),
            ],
        }
    }

    pub fn gpu(&self, id: GpuId) -> Option<&GpuQosArbiter> {
        self.gpus.get(usize::from(id.0))
    }

    /// Bit `i` is set while adapter `i` has compositor motion.
    pub fn pacing_gpu_mask(&self, now_ns: u64) -> u64 {
        let n = self.gpus.len();
        let mut mask = 0u64;
        let mut i = 0usize;
        while i < n {
            if self.gpus[i].motion_active(now_ns) {
                mask |= 1u64 << i;
            }
            i += 1;
        }
        mask
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use GpuClass::*;

    #[test]
    fn per_gpu_arbiter_isolates_dgpu_ai_from_igpu_compositor_pressure() {
        let config = GpuQosConfig::default();
        let multi = MultiGpuQosArbiter::new(config);
        let (igpu, dgpu) = (multi.gpu(GpuId(0)).unwrap(), multi.gpu(GpuId(1)).unwrap());
        assert!(multi.gpu(GpuId(MAX_GPUS as u16)).is_none());
        let now = 10_000_000_000;
        igpu.compositor_motion(now);
        igpu.compositor_deadline(now + 1_000_000);
        assert_eq!(multi.pacing_gpu_mask(now), 1);
        assert!(igpu.should_yield(BackgroundAi, now));
        assert!(!igpu.should_yield(CompositorRt, now));
        assert_eq!(igpu.recommended_slice_ns(BackgroundAi, now), config.motion_slice_ns[BackgroundAi as usize]);
        for class in [RealtimeAi, InteractiveAi, BackgroundAi, GuestVm] {
            assert!(!dgpu.should_yield(class, now));
            assert_eq!(dgpu.recommended_slice_ns(class, now), config.idle_slice_ns[class as usize]);
        }
        let later = now + config.motion_window_ns;
        assert_eq!(multi.pacing_gpu_mask(later), 0);
        assert!(!igpu.should_yield(BackgroundAi, later));

        dgpu.begin(RealtimeAi, now);
        assert!(dgpu.should_yield(BackgroundAi, now));
        assert!(dgpu.should_yield(GuestVm, now));
        assert!(dgpu.should_yield(InteractiveAi, now));
        assert!(!dgpu.should_yield(RealtimeAi, now));
        assert!(!dgpu.should_yield(InteractiveUi, now));
        assert!(!igpu.should_yield(BackgroundAi, later));
        dgpu.end(RealtimeAi);
        dgpu.end(RealtimeAi);
        assert!(!dgpu.should_yield(BackgroundAi, now));
        dgpu.begin(RealtimeAi, now);
        assert!(dgpu.is_active(RealtimeAi), "an unpaired end does not wrap the count");
    }

    #[test]
    fn unbroken_realtime_work_lets_one_step_through_per_starvation_floor() {
        let arbiter = GpuQosArbiter::default();
        let floor = GpuQosConfig::default().starvation_floor_ns;
        let start = 5 * floor;
        arbiter.begin(RealtimeAi, start);
        assert!(arbiter.should_yield(BackgroundAi, start + floor - 1));
        assert!(!arbiter.should_yield(BackgroundAi, start + floor));
        arbiter.begin(BackgroundAi, start + floor);
        arbiter.end(BackgroundAi);
        assert!(arbiter.should_yield(BackgroundAi, start + floor + 1));
    }

    #[test]
    fn synthetic_input_frames_keep_their_deadline_under_ai_compute_load() {
        const FRAME: u64 = 8_333_333;
        const TICK: u64 = 250_000;
        let config = GpuQosConfig { starvation_floor_ns: 200_000_000, ..Default::default() };
        let arbiter = GpuQosArbiter::new(config);
        let classes = [InteractiveAi, BackgroundAi];
        let (mut busy_until, mut steps) = ([0u64; 2], [0u32; 2]);
        let mut starved_steps = 0;
        let start = 10_000_000_000;
        arbiter.begin(RealtimeAi, start);
        for frame in 0..240u64 {
            let begin = start + frame * FRAME;
            let deadline = begin + FRAME;
            // Input moved the UI: the compositor publishes motion and its deadline.
            arbiter.sync_from_pacing_snapshot(begin, begin + config.motion_window_ns, deadline);
            if frame == 180 { arbiter.end(RealtimeAi); }
            for tick in 0..FRAME / TICK {
                let now = begin + tick * TICK;
                for (i, class) in classes.into_iter().enumerate() {
                    if busy_until[i] != 0 && now >= busy_until[i] {
                        arbiter.end(class);
                        busy_until[i] = 0;
                    }
                    if busy_until[i] == 0 && arbiter.try_begin(class, now) {
                        assert!(deadline - now > config.deadline_guard_ns, "AI started inside the guard");
                        busy_until[i] = now + arbiter.recommended_slice_ns(class, now);
                        steps[i] += 1;
                        starved_steps += u32::from(frame < 180);
                    }
                }
                if tick == 24 {
                    assert!(arbiter.try_begin(CompositorRt, now));
                    arbiter.end(CompositorRt);
                    arbiter.compositor_frame_done(now + 1_000_000);
                }
            }
            assert!(arbiter.recommended_slice_ns(BackgroundAi, begin) < config.deadline_guard_ns);
        }
        assert!(arbiter.ai_yield_count() > 0);
        assert_eq!(arbiter.compositor_miss_count(), 0);
        // 1.5 s of unbroken realtime work, 200 ms floor: each class gets a step now and then.
        assert!((8..=16).contains(&starved_steps), "{starved_steps}");
        assert!(steps.iter().all(|&n| n > 60), "{steps:?}");
        arbiter.compositor_frame_done(start + 241 * FRAME);
        assert_eq!(arbiter.compositor_miss_count(), 1);
    }

    #[test]
    fn a_stale_pacing_stamp_is_not_motion() {
        let arbiter = GpuQosArbiter::default();
        arbiter.sync_from_pacing_snapshot(1_000, 3_600_000_000_000, 0);
        assert!(!arbiter.motion_active(1_000));
        arbiter.sync_from_pacing_snapshot(1_000, 2_000, 0);
        assert!(arbiter.motion_active(1_999) && !arbiter.motion_active(2_000));
    }
}
