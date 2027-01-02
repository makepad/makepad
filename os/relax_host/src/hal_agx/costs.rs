// SPDX-License-Identifier: MIT OR Apache-2.0
//! What the desktop's frames cost, in the log while it draws.
#![forbid(unsafe_code)]

use makepad_hal::session::RecentTimes;

const LOG_NS: u64 = 2_000_000_000;
/// Fewer frames than this in `LOG_NS` say nothing, unless one is slow.
const LOG_FRAMES: u32 = 10;
const SLOW_NS: u64 = 25_000_000;

/// One presented frame of the desktop.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FrameCost {
    pub passes: u32,
    pub draws: u32,
    /// GPU time of its passes, without the time behind other work.
    pub gpu_ns: u64,
    /// From its queueing to its first pass in the firmware.
    pub queue_ns: u64,
    /// How long its window pass had no free buffer to draw.
    pub buffer_ns: u64,
    /// From its queueing to its end.
    pub total_ns: u64,
}

/// The frames since the last line.
#[derive(Default)]
pub(super) struct DesktopCosts {
    frames: u32,
    sum: FrameCost,
    worst_ns: u64,
    /// GPU time of everything else: apps' frames, and the desktop's that no window shows.
    other_ns: u64,
    /// Submission to observed end of each desktop frame, and GPU time of each other one.
    fence: RecentTimes,
    other: RecentTimes,
    /// From an input event to the app's build of the frame that answers it.
    input: RecentTimes,
    logged: Option<u64>,
}

impl DesktopCosts {
    pub fn other(&mut self, gpu_ns: u64) {
        self.other_ns += gpu_ns;
        self.other.push(gpu_ns);
    }

    pub fn input(&mut self, latency_ns: u64) { self.input.push(latency_ns); }

    /// Counts a frame that ended at `now`. The line that is due, as means per frame: at most one
    /// every `LOG_NS`, and only for a desktop in motion or a slow frame.
    pub fn frame(&mut self, f: FrameCost, now: u64) -> Option<String> {
        self.frames += 1;
        self.sum.passes += f.passes;
        self.sum.draws += f.draws;
        self.sum.gpu_ns += f.gpu_ns;
        self.sum.queue_ns += f.queue_ns;
        self.sum.buffer_ns += f.buffer_ns;
        self.sum.total_ns += f.total_ns;
        self.worst_ns = self.worst_ns.max(f.total_ns);
        self.fence.push(f.total_ns.saturating_sub(f.queue_ns));
        let since = now.saturating_sub(*self.logged.get_or_insert(now));
        if since < LOG_NS { return None; }
        let c = std::mem::replace(self, Self { logged: Some(now), ..Self::default() });
        if c.frames < LOG_FRAMES && c.worst_ns <= SLOW_NS { return None; }
        let ms = |ns: u64| ns as f64 / 1e6 / f64::from(c.frames);
        // `-`: there was none.
        let tail = |t: &RecentTimes, p| t.percentile_ns(p).map_or("-".into(), |ns| format!("{:.2}ms", ns as f64 / 1e6));
        Some(format!("frames={} fps={:.1} passes={} draws={} gpu={:.1}ms other={:.1}ms queue={:.1}ms buffer={:.1}ms total={:.1}ms worst={:.1}ms fence_p95={} other_p95={} input_p99={}",
            c.frames, f64::from(c.frames) * 1e9 / since as f64, c.sum.passes.div_ceil(c.frames), c.sum.draws.div_ceil(c.frames),
            ms(c.sum.gpu_ns), ms(c.other_ns), ms(c.sum.queue_ns), ms(c.sum.buffer_ns), ms(c.sum.total_ns), c.worst_ns as f64 / 1e6,
            tail(&c.fence, 95), tail(&c.other, 95), tail(&c.input, 99)))
    }
}

#[test]
fn a_desktop_in_motion_or_a_slow_frame_is_logged_every_two_seconds_at_most() {
    const MS: u64 = 1_000_000;
    let mut costs = DesktopCosts::default();
    let frame = |total: u64| FrameCost { passes: 3, draws: 40, gpu_ns: 5 * MS, queue_ns: 2 * MS, buffer_ns: MS, total_ns: total * MS };
    for n in 0..20 {
        costs.other(80 * MS);
        assert_eq!(costs.frame(frame(95), 1 + n * 100 * MS), None, "{n}");
    }
    costs.other(80 * MS);
    costs.input(MS / 4);
    assert_eq!(costs.frame(frame(99), 1 + 2000 * MS).as_deref(),
        Some("frames=21 fps=10.5 passes=3 draws=40 gpu=5.0ms other=80.0ms queue=2.0ms buffer=1.0ms total=95.2ms worst=99.0ms fence_p95=93.00ms other_p95=80.00ms input_p99=0.25ms"));
    // A quick frame a second says nothing.
    for n in 3..9 { assert_eq!(costs.frame(frame(9), n * 1000 * MS), None, "{n}"); }
    assert!((9..12).find_map(|n| costs.frame(frame(40), n * 1000 * MS)).is_some_and(|line| line.ends_with("worst=40.0ms fence_p95=38.00ms other_p95=- input_p99=-")));
}
