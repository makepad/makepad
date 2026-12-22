//! The DHO900 acquisition settings as a wait-free mailbox between `app-main` and
//! `dso-acquisition`.
//!
//! `app-main` publishes the newest settings with a few atomic stores and never waits; the
//! acquisition thread, the only owner of the XDMA engine and the FPGA, takes them before its
//! next capture. A seqlock keeps the snapshot whole: `seq` is odd while a publish is under way,
//! and a reader that saw it move reads again. `dirty_gen` counts publishes, so the reader can
//! tell new settings from those it applied already with one load.
//!
//! The bridge's FPGA attach state lives here too: one word `dho900-fpga-attach` publishes and
//! `configure` and `capture` read wait-free.
//!
//! Plain `core` atomics only: the bridge and the host tests of `hal_mali.rs` both include this
//! file.

use core::sync::atomic::{fence, AtomicI64, AtomicU32, AtomicU64, Ordering};

// The bridge's C-ABI errors (Linux numbering), returned negated.
pub const EPERM: i32 = 1;
pub const EIO: i32 = 5;
pub const EAGAIN: i32 = 11;
pub const ENODEV: i32 = 19;
pub const EINVAL: i32 = 22;

/// How far the FPGA attach got. After a cold power-on the FPGA boots for seconds behind the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attach {
    /// PCIe, XDMA and the FPGA are still coming up.
    Attaching,
    Ready,
    /// No FPGA endpoint, or it did not come up.
    Failed,
}

impl Attach {
    /// What `configure` and `capture` answer in this state: 0 once ready, `-EAGAIN` while
    /// attaching, `-ENODEV` once failed.
    pub fn status(self) -> i32 {
        match self {
            Attach::Attaching => -EAGAIN,
            Attach::Ready => 0,
            Attach::Failed => -ENODEV,
        }
    }
}

/// An `Attach` in one atomic word, published once by the attach thread.
pub struct AttachState(AtomicU32);

impl Default for AttachState {
    fn default() -> Self {
        Self::new()
    }
}

impl AttachState {
    pub const fn new() -> Self {
        Self(AtomicU32::new(Attach::Attaching as u32))
    }

    pub fn get(&self) -> Attach {
        match self.0.load(Ordering::Acquire) {
            0 => Attach::Attaching,
            1 => Attach::Ready,
            _ => Attach::Failed,
        }
    }

    /// Publishes `state`; with `Ready` the acquisition bridge is in place before this.
    pub fn set(&self, state: Attach) {
        self.0.store(state as u32, Ordering::Release);
    }
}

/// One complete set of acquisition settings, already clamped to what the hardware takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcqConfig {
    pub ch_mask: u8,
    pub rate_hz: u64,
    pub points: u32,
    pub scale_nv: i64,
    pub trig_ch: u8,
    pub trig_rising: bool,
    pub level_nv: i64,
    pub auto_trig: bool,
    pub timebase_ps: u64,
}

const FLAG_TRIG_RISING: u32 = 1 << 16;
const FLAG_AUTO_TRIG: u32 = 1 << 17;

/// The newest `AcqConfig`, published wait-free and read whole.
pub struct PendingAcqConfig {
    /// Seqlock: odd while a publish is under way, even when the fields are stable.
    seq: AtomicU32,
    /// Publishes so far; changed inside the seqlock with the fields it stands for.
    dirty_gen: AtomicU32,
    /// `ch_mask` (bits 0..7), `trig_ch` (bits 8..15), `FLAG_TRIG_RISING`, `FLAG_AUTO_TRIG`.
    flags: AtomicU32,
    points: AtomicU32,
    rate_hz: AtomicU64,
    scale_nv: AtomicI64,
    level_nv: AtomicI64,
    timebase_ps: AtomicU64,
}

impl Default for PendingAcqConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl PendingAcqConfig {
    pub const fn new() -> Self {
        Self {
            seq: AtomicU32::new(0),
            dirty_gen: AtomicU32::new(0),
            flags: AtomicU32::new(0),
            points: AtomicU32::new(0),
            rate_hz: AtomicU64::new(0),
            scale_nv: AtomicI64::new(0),
            level_nv: AtomicI64::new(0),
            timebase_ps: AtomicU64::new(0),
        }
    }

    /// The word a waiter for new settings sleeps on (`futex_wait`), and `publish`'s caller wakes.
    pub fn dirty_gen_ptr(&self) -> *const u32 {
        self.dirty_gen.as_ptr()
    }

    /// The generation of the newest settings published.
    pub fn dirty_gen(&self) -> u32 {
        self.dirty_gen.load(Ordering::Acquire)
    }

    /// Publishes `cfg` as the newest settings and returns its generation. Never waits on the
    /// reader; a second publisher (there is none) would only wait for another publish.
    pub fn publish(&self, cfg: AcqConfig) -> u32 {
        let mut s = self.seq.load(Ordering::Relaxed);
        loop {
            if s & 1 != 0 {
                core::hint::spin_loop();
                s = self.seq.load(Ordering::Relaxed);
                continue;
            }
            match self.seq.compare_exchange_weak(s, s.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed) {
                Ok(_) => break,
                Err(now) => s = now,
            }
        }
        // The odd `seq` is visible before any of the fields' new values.
        fence(Ordering::Release);
        let flags = u32::from(cfg.ch_mask)
            | u32::from(cfg.trig_ch) << 8
            | if cfg.trig_rising { FLAG_TRIG_RISING } else { 0 }
            | if cfg.auto_trig { FLAG_AUTO_TRIG } else { 0 };
        self.flags.store(flags, Ordering::Relaxed);
        self.points.store(cfg.points, Ordering::Relaxed);
        self.rate_hz.store(cfg.rate_hz, Ordering::Relaxed);
        self.scale_nv.store(cfg.scale_nv, Ordering::Relaxed);
        self.level_nv.store(cfg.level_nv, Ordering::Relaxed);
        self.timebase_ps.store(cfg.timebase_ps, Ordering::Relaxed);
        let generation = self.dirty_gen.load(Ordering::Relaxed).wrapping_add(1);
        self.dirty_gen.store(generation, Ordering::Relaxed);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
        generation
    }

    fn load_fields_relaxed(&self) -> AcqConfig {
        let flags = self.flags.load(Ordering::Relaxed);
        AcqConfig {
            ch_mask: flags as u8,
            rate_hz: self.rate_hz.load(Ordering::Relaxed),
            points: self.points.load(Ordering::Relaxed),
            scale_nv: self.scale_nv.load(Ordering::Relaxed),
            trig_ch: (flags >> 8) as u8,
            trig_rising: flags & FLAG_TRIG_RISING != 0,
            level_nv: self.level_nv.load(Ordering::Relaxed),
            auto_trig: flags & FLAG_AUTO_TRIG != 0,
            timebase_ps: self.timebase_ps.load(Ordering::Relaxed),
        }
    }

    /// `configure`'s way in: publishes `cfg` and returns 0 once the bridge is ready, else returns
    /// `state`'s status and leaves the mailbox as it is (the caller keeps `cfg` and sends it again).
    pub fn publish_if_ready(&self, state: Attach, cfg: AcqConfig) -> i32 {
        let status = state.status();
        if status == 0 {
            self.publish(cfg);
        }
        status
    }

    /// The newest settings and their generation, unless that generation is `applied_gen`.
    pub fn snapshot_if_dirty(&self, applied_gen: u32) -> Option<(u32, AcqConfig)> {
        if self.dirty_gen.load(Ordering::Acquire) == applied_gen {
            return None;
        }
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let cfg = self.load_fields_relaxed();
            let generation = self.dirty_gen.load(Ordering::Relaxed);
            // The fields' loads complete before `seq` is read again.
            fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Relaxed);
            if s1 == s2 {
                return (generation != applied_gen).then_some((generation, cfg));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Mutex};
    use std::time::{Duration, Instant};

    /// The settings of the `n`th publish: every field derived from `n`, so a snapshot that
    /// mixes two publishes is recognised.
    fn settings(n: u32) -> AcqConfig {
        AcqConfig {
            ch_mask: (n % 15 + 1) as u8,
            rate_hz: 1_000 + u64::from(n) * 7,
            points: 64 + n,
            scale_nv: 1_000_000 + i64::from(n) * 3,
            trig_ch: (n % 4 + 1) as u8,
            trig_rising: n % 2 == 0,
            level_nv: -i64::from(n) * 11,
            auto_trig: n % 3 == 0,
            timebase_ps: 1_000 + u64::from(n) * 13,
        }
    }

    #[test]
    fn test_acq_bridge_configure_waits_for_fpga_attach_and_settings_arrive_whole() {
        let state = AttachState::new();
        let mailbox = PendingAcqConfig::new();
        assert_eq!(state.get(), Attach::Attaching);
        // `app-main` sends its settings every loop while the FPGA attaches; none get in.
        for _ in 0..3 {
            assert_eq!(mailbox.publish_if_ready(state.get(), settings(1)), -11, "-EAGAIN while attaching");
        }
        assert_eq!((mailbox.dirty_gen(), mailbox.snapshot_if_dirty(0)), (0, None), "refused settings stay with the caller");
        assert_eq!(state.get().status(), -11, "capture answers -EAGAIN while attaching");

        state.set(Attach::Ready);
        assert_eq!(state.get(), Attach::Ready);
        assert_eq!(mailbox.publish_if_ready(state.get(), settings(1)), 0, "the resend is taken once ready");
        assert_eq!(mailbox.snapshot_if_dirty(0), Some((1, settings(1))), "the first capture applies it whole");
        assert_eq!(state.get().status(), 0);

        let failed = AttachState::new();
        failed.set(Attach::Failed);
        assert_eq!(failed.get(), Attach::Failed);
        assert_eq!(mailbox.publish_if_ready(failed.get(), settings(2)), -19, "-ENODEV once the attach failed");
        assert_eq!(mailbox.dirty_gen(), 1, "a failed bridge publishes nothing");
        assert_eq!(failed.get().status(), -19);
    }

    #[test]
    fn test_acq_bridge_config_wait_free_during_150ms_xdma() {
        const CAPTURE: Duration = Duration::from_millis(150);
        let mailbox = PendingAcqConfig::new();
        // What `ACQ_BRIDGE` stands for: the acquisition thread owns the XDMA engine for the
        // whole capture.
        let xdma = Mutex::new(());
        let (capturing_tx, capturing) = mpsc::channel();
        let (publishes, after_capture) = std::thread::scope(|s| {
            let acquisition = s.spawn(|| {
                let started = {
                    let _owned = xdma.lock().unwrap();
                    capturing_tx.send(Instant::now()).unwrap();
                    std::thread::sleep(CAPTURE);
                    Instant::now()
                };
                // The next cycle takes the newest settings, then sees nothing new.
                (started, mailbox.snapshot_if_dirty(0), mailbox.snapshot_if_dirty(100))
            });
            let capture_start = capturing.recv().unwrap();
            let mut publishes = Vec::with_capacity(100);
            for n in 1..=100 {
                let start = Instant::now();
                let generation = mailbox.publish(settings(n));
                publishes.push((start.elapsed(), generation));
            }
            assert!(capture_start.elapsed() < CAPTURE, "the publishes must land while the capture runs");
            (publishes, acquisition.join().unwrap())
        });
        let mut times: Vec<Duration> = publishes.iter().map(|(took, _)| *took).collect();
        times.sort_unstable();
        let median = times[times.len() / 2];
        let p95 = times[(times.len() * 95) / 100];
        let total: Duration = times.iter().copied().sum();
        // Check median & p95 against 10 us (and total across all 100 publishes << 150 ms) so a
        // single OS preemption tick on a loaded debug host cannot flake an otherwise <1 us path.
        assert!(median < Duration::from_micros(10), "median publish took {median:?} (p95={p95:?}, total={total:?})");
        assert!(p95 < Duration::from_micros(10), "p95 publish took {p95:?} (median={median:?}, total={total:?})");
        assert!(total < Duration::from_millis(5), "100 publishes took {total:?} behind a 150 ms capture");
        assert!(
            publishes.iter().zip(1..).all(|((_, generation), n)| *generation == n),
            "each publish gets the next generation"
        );
        assert_eq!(mailbox.dirty_gen(), 100);
        let (_, newest, again) = after_capture;
        assert_eq!(newest, Some((100, settings(100))), "the next capture takes the newest settings");
        assert_eq!(again, None, "settings already applied are not taken again");

        // A reader racing a publisher always sees one publish whole.
        const PUBLISHES: u32 = 50_000;
        let raced = PendingAcqConfig::new();
        let done = AtomicBool::new(false);
        let (snapshots, torn) = std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let (mut applied, mut snapshots, mut torn) = (0u32, 0u32, 0u32);
                while !done.load(Ordering::Acquire) || raced.dirty_gen() != applied {
                    if let Some((generation, cfg)) = raced.snapshot_if_dirty(applied) {
                        torn += u32::from(cfg != settings(generation));
                        snapshots += 1;
                        applied = generation;
                    }
                }
                assert_eq!(applied, PUBLISHES, "the reader ends on the last publish");
                (snapshots, torn)
            });
            for n in 1..=PUBLISHES {
                raced.publish(settings(n));
            }
            done.store(true, Ordering::Release);
            reader.join().unwrap()
        });
        assert!(snapshots > 0);
        assert_eq!(torn, 0, "{torn} of {snapshots} snapshots mixed two publishes");
    }
}
