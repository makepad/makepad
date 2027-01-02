//! Adaptive effects governor — the "thermometer".
//!
//! A game the AI wrote can ask for anything, on hardware from a desktop to a headset or a
//! browser, so a host measures its own frames and thins its own effects to keep the display's
//! beat. [`Thermometer`] is the one governor: it turns frame times into an effects quality in
//! 0..=1, and [`crate::fx_budget::FxBudget`] turns that quality into what the renderer spends.
//! It never touches the render resolution, and nothing it dials is simulated: devices in one
//! session may run at different qualities and stay in step.
//!
//! **It decides on percentiles, never a mean.** A shader compile, a chunk rebuild or an OS stall
//! makes one enormous frame; a governor that reacts to it cuts for a hiccup that never recurs.
//!
//! **It cuts by how far over budget the frames are, and restores lazily.** Frames several beats
//! long shed much of the effects at once, frames slightly over shed a sliver. A restore waits,
//! and one the device could not hold goes back to the level that held and waits twice as long.

/// Frames longer than this are a stall (a tab switch, a debugger), not a frame time.
const MAX_FRAME_MS: f64 = 1000.0;
/// Frames this long after new render targets are not measured: building targets and their
/// pipelines costs a few frames that say nothing about the picture's steady cost.
const SETTLE_SECONDS: f64 = 0.5;

/// What a frame cost, as the governor measured it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameCost {
    /// The GPU's own time for the frame: it shows the headroom a beat leaves.
    #[default]
    Gpu,
    /// How late the frame came after its beat, where the platform measures no GPU time (a
    /// browser): it shows only missed beats, never headroom.
    Late,
}

/// A browser's clock (`Date.now`) reads whole milliseconds: a frame on the beat can read up to
/// this much late.
const CLOCK_GRAIN_MS: f32 = 1.0;

impl FrameCost {
    /// The p90 cost over which the governor cuts, and under which effects come back, on a display
    /// beat of `beat_ms`. GPU time shows the headroom a beat leaves: over 80% of it cuts, under
    /// 60% restores. Lateness shows only missed beats, so a small steady overrun cuts (15% of the
    /// beat: under ~52 FPS at 60 Hz) and effects come back only while frames keep the beat
    /// (within 4% of it); neither line is finer than the clock can tell ([`CLOCK_GRAIN_MS`]).
    fn lines(self, beat_ms: f32) -> (f32, f32) {
        match self {
            FrameCost::Gpu => (beat_ms * 0.8, beat_ms * 0.6),
            FrameCost::Late => ((beat_ms * 0.15).max(2.0 * CLOCK_GRAIN_MS), (beat_ms * 0.04).max(CLOCK_GRAIN_MS)),
        }
    }

    /// How many times its allowance a frame of `cost_ms` took (1 at the cut line).
    fn overrun(self, cost_ms: f32, beat_ms: f32) -> f32 {
        let cut = self.lines(beat_ms).0;
        match self {
            FrameCost::Gpu => cost_ms / cut,
            FrameCost::Late => (beat_ms + cost_ms) / (beat_ms + cut),
        }
    }
}

/// Display refresh rates the measured beat snaps to (a display slower than 60 Hz is held to 60).
const REFRESH_CLASSES: [f64; 6] = [60.0, 90.0, 120.0, 144.0, 165.0, 240.0];
/// Frame intervals the beat estimate looks at, and frames between two looks.
const BEAT_RING: usize = 120;
const BEAT_LOOK: u32 = 30;
/// Looks in a row that must agree before the beat speeds up, or slows down.
const BEAT_FASTER: u32 = 2;
const BEAT_SLOWER: u32 = 16;

/// Whether frames `interval_ms` apart keep up with a `class` Hz display, within a tenth for timing
/// jitter.
fn keeps_up(interval_ms: f64, class: f64) -> bool {
    1000.0 / interval_ms.max(1.0) >= class * 0.9
}

/// The fastest refresh class `interval_ms` keeps up with.
fn refresh_class(interval_ms: f64) -> f64 {
    REFRESH_CLASSES.into_iter().rev().find(|class| keeps_up(interval_ms, *class)).unwrap_or(REFRESH_CLASSES[0])
}

/// The display's beat as the frames show it. A display paces light frames (a loading card, a
/// menu, a quiet view) at its refresh, so the cadence the fastest quarter of frames keeps up is
/// the refresh: a 120 Hz display shows ~8.3 ms between them, a 60 Hz one never much less than
/// ~16.7 ms. The beat
/// speeds up on two looks; it slows only on sustained slower frames that show room in the current
/// beat (the display or the CPU pacing them, not the GPU): a GPU cost under the beat's target
/// where it is measured, else nine frames in ten keeping the slower beat, which a GPU falling
/// behind does not (it spaces frames two and three beats apart). So a GPU-bound stretch at
/// 35-50 FPS on a 120 Hz display still aims at 120.
struct DisplayBeat {
    intervals: [f32; BEAT_RING],
    next: usize,
    filled: usize,
    since_look: u32,
    faster: u32,
    slower: u32,
    hz: f64,
    /// The host named the refresh: nothing is learned.
    told: bool,
}

impl Default for DisplayBeat {
    fn default() -> Self {
        Self { intervals: [0.0; BEAT_RING], next: 0, filled: 0, since_look: 0, faster: 0, slower: 0, hz: REFRESH_CLASSES[0], told: false }
    }
}

impl DisplayBeat {
    fn ms(&self) -> f64 {
        1000.0 / self.hz
    }

    /// One frame `interval_ms` after the last. `cost_ms` is the GPU's recent p90, where it is
    /// measured; without it only the frames' own pacing shows headroom. Returns whether the beat
    /// changed.
    fn frame(&mut self, interval_ms: f64, cost_ms: Option<f32>) -> bool {
        // Back-to-back events and long stalls say nothing about the display.
        if self.told || !(2.0..=100.0).contains(&interval_ms) {
            return false;
        }
        self.intervals[self.next] = interval_ms as f32;
        self.next = (self.next + 1) % BEAT_RING;
        self.filled = (self.filled + 1).min(BEAT_RING);
        self.since_look += 1;
        if self.since_look < BEAT_LOOK || self.filled < BEAT_RING / 2 {
            return false;
        }
        self.since_look = 0;
        let mut window = self.intervals;
        let window = &mut window[..self.filled];
        let at = window.len() / 4;
        let hz = refresh_class(*window.select_nth_unstable_by(at, f32::total_cmp).1 as f64);
        let headroom = match cost_ms {
            Some(cost) => cost < FrameCost::Gpu.lines(self.ms() as f32).0,
            None => {
                let at = window.len() * 9 / 10;
                keeps_up(*window.select_nth_unstable_by(at, f32::total_cmp).1 as f64, hz)
            }
        };
        let (faster, slower) = if hz > self.hz { (self.faster + 1, 0) } else if hz < self.hz && headroom { (0, self.slower + 1) } else { (0, 0) };
        (self.faster, self.slower) = (faster, slower);
        if faster >= BEAT_FASTER || slower >= BEAT_SLOWER {
            self.hz = hz;
            (self.faster, self.slower) = (0, 0);
            return true;
        }
        false
    }
}

/// Frame costs the governor keeps (half a second of them at 240 Hz).
const COST_RING: usize = 128;
/// The window the costs are read over; frames too slow to put [`MIN_WINDOW_FRAMES`] in it are read
/// over up to [`LONG_WINDOW_SECONDS`].
const WINDOW_SECONDS: f64 = 0.4;
const LONG_WINDOW_SECONDS: f64 = 1.0;
const MIN_WINDOW_SECONDS: f64 = 0.25;
const MIN_WINDOW_FRAMES: usize = 8;
/// The fewest frames a decision takes, however slow they are.
const MIN_SLOW_FRAMES: usize = 4;
/// How often the governor looks at the window (seconds).
const LOOK_SECONDS: f64 = 0.125;
/// Over the cut line this long cuts: longer than the window, so a burst of slow frames that leaves
/// it again (an explosion, a stall of a quarter second) never cuts.
const CUT_SECONDS: f64 = 0.6;
/// Half the window's frames this many beats long cut at once, after [`SEVERE_SECONDS`] of them.
const SEVERE_BEATS: f32 = 2.5;
const SEVERE_SECONDS: f64 = 0.35;
/// Under the restore line this long brings effects back; a restore cut again within
/// [`BOUNCE_SECONDS`] doubles the wait, up to [`MAX_RESTORE_SECONDS`], and one that held halves it.
const RESTORE_SECONDS: f64 = 2.0;
const MAX_RESTORE_SECONDS: f64 = 32.0;
const BOUNCE_SECONDS: f64 = 8.0;
/// The least and the most quality one cut takes.
const MIN_CUT: f32 = 0.04;
const MAX_CUT: f32 = 0.4;
/// The first restore's quality; each one that holds makes the next half of it larger.
const RESTORE_STEP: f32 = 0.08;
const MAX_RESTORE_STEP: f32 = 0.24;
/// How fast the rendered quality moves to its target, per second.
const CUT_RATE: f32 = 1.5;
const RESTORE_RATE: f32 = 0.2;

/// Moves the effects quality while frames cost more than the display's beat allows, and restores
/// it lazily. It aims at the display's own refresh ([`DisplayBeat`]) and decides in seconds, the
/// same at any refresh: the p90 of the last [`WINDOW_SECONDS`] against its cost's lines
/// ([`FrameCost::lines`]). The quality the frames render with ([`Thermometer::fx_quality`]) glides
/// to each target, and only frames at the target are measured.
///
/// A frame the display paces arrives once a beat however little it cost, so the time between
/// frames is never the GPU's cost: at 60 Hz every frame would read 16.7 ms, over the GPU's 80%
/// line, and cut to the floor on any GPU. Without GPU time the cost is how late a frame came.
pub struct Thermometer {
    last_time: Option<f64>,
    /// The latest frame's milliseconds, smoothed for a readout.
    frame_ms: f64,
    beat: DisplayBeat,
    cost: FrameCost,
    /// Frames before this time are not measured ([`SETTLE_SECONDS`]).
    settle_until: f64,
    /// Measured frames: (seconds, cost in milliseconds).
    costs: [(f64, f32); COST_RING],
    next_cost: usize,
    /// Only frames from this time on count: the current target's own.
    window_from: f64,
    next_look: f64,
    p90: Option<f32>,
    over_since: Option<f64>,
    under_since: Option<f64>,
    fx: f32,
    target: f32,
    /// The latest restore not cut since: when, and the target it left.
    restored: Option<(f64, f32)>,
    restore_step: f32,
    restore_hold: f64,
    held: Option<f32>,
}

impl Default for Thermometer {
    fn default() -> Self {
        Self {
            last_time: None,
            frame_ms: 0.0,
            beat: DisplayBeat::default(),
            cost: FrameCost::Gpu,
            settle_until: f64::NEG_INFINITY,
            costs: [(f64::NEG_INFINITY, 0.0); COST_RING],
            next_cost: 0,
            window_from: f64::NEG_INFINITY,
            next_look: f64::NEG_INFINITY,
            p90: None,
            over_since: None,
            under_since: None,
            fx: 1.0,
            target: 1.0,
            restored: None,
            restore_step: RESTORE_STEP,
            restore_hold: RESTORE_SECONDS,
            held: None,
        }
    }
}

/// The measured window's middle and slow frames, in milliseconds.
struct WindowCost {
    median: f32,
    p90: f32,
}

impl Thermometer {
    /// One frame at `now` (seconds on any steady clock), which the GPU took `gpu` seconds for
    /// where the platform measures it. Every frame's interval teaches the display's beat; a paused
    /// frame (a world loading, the tab coming back) is not measured: loading never cuts quality.
    /// Returns whether the target quality changed.
    pub fn frame(&mut self, now: f64, paused: bool, gpu: Option<f64>) -> bool {
        let Some(last) = self.last_time.replace(now) else {
            self.window_from = now;
            return false;
        };
        let ms = (now - last) * 1000.0;
        if !(0.0..=MAX_FRAME_MS).contains(&ms) {
            return false;
        }
        self.glide(now, (now - last) as f32);
        let cost_p90 = self.p90.filter(|_| self.cost == FrameCost::Gpu);
        if self.beat.frame(ms, cost_p90) {
            // Costs late against the old beat mean nothing against the new one.
            self.restart_window(now);
        }
        if paused {
            self.restart_window(now);
            return false;
        }
        if now < self.settle_until {
            return false;
        }
        self.frame_ms = if self.frame_ms == 0.0 { ms } else { self.frame_ms * 0.9 + ms * 0.1 };
        let (cost, cost_ms) = match gpu.filter(|s| s.is_finite() && *s > 0.0) {
            Some(gpu) => (FrameCost::Gpu, gpu * 1000.0),
            None => (FrameCost::Late, (ms - self.beat.ms()).max(0.0)),
        };
        if cost != self.cost {
            self.cost = cost;
            self.restart_window(now);
        }
        self.costs[self.next_cost] = (now, cost_ms as f32);
        self.next_cost = (self.next_cost + 1) % COST_RING;
        if self.held.is_some() || now < self.next_look {
            return false;
        }
        self.next_look = now + LOOK_SECONDS;
        self.look(now)
    }

    /// Move the rendered quality toward the target; frames on the way are not measured.
    fn glide(&mut self, now: f64, dt: f32) {
        if self.fx == self.target { return; }
        self.fx = if self.fx > self.target { (self.fx - CUT_RATE * dt).max(self.target) } else { (self.fx + RESTORE_RATE * dt).min(self.target) };
        self.restart_window(now);
    }

    /// The costs of this target's frames in the window, once there are enough of them.
    fn window_cost(&self, now: f64) -> Option<WindowCost> {
        if now - self.window_from < MIN_WINDOW_SECONDS {
            return None;
        }
        let mut window = [0.0f32; COST_RING];
        let mut gather = |seconds: f64| {
            let from = now - seconds;
            let mut count = 0;
            for &(at, ms) in &self.costs {
                if at > self.window_from && at >= from {
                    window[count] = ms;
                    count += 1;
                }
            }
            count
        };
        let mut count = gather(WINDOW_SECONDS);
        if count < MIN_WINDOW_FRAMES {
            count = gather(LONG_WINDOW_SECONDS);
        }
        if count < MIN_SLOW_FRAMES {
            return None;
        }
        let window = &mut window[..count];
        window.sort_unstable_by(f32::total_cmp);
        Some(WindowCost { median: window[(count - 1) / 2], p90: window[(count * 9 / 10).min(count - 1)] })
    }

    fn look(&mut self, now: f64) -> bool {
        let Some(WindowCost { median, p90 }) = self.window_cost(now) else { return false };
        self.p90 = Some(p90);
        let beat_ms = self.beat.ms() as f32;
        let (cut, restore) = self.lines();
        let severe = median > match self.cost {
            FrameCost::Gpu => beat_ms * SEVERE_BEATS,
            FrameCost::Late => beat_ms * (SEVERE_BEATS - 1.0),
        } && now - self.window_from >= SEVERE_SECONDS;
        if p90 > cut {
            self.under_since = None;
            let since = *self.over_since.get_or_insert(now);
            if self.target > 0.0 && (severe || now - since >= CUT_SECONDS) {
                self.cut(now, self.cost.overrun(if severe { median } else { p90 }, beat_ms));
                return true;
            }
        } else if p90 < restore {
            self.over_since = None;
            let since = *self.under_since.get_or_insert(now);
            if now - since >= self.restore_hold && self.target < 1.0 {
                self.restore(now);
                return true;
            }
        } else {
            self.over_since = None;
            self.under_since = None;
        }
        false
    }

    /// Lower the target by how far over the allowance the frames are. A restore this soon undone
    /// goes back at least to the level that held before it.
    fn cut(&mut self, now: f64, overrun: f32) {
        self.target -= (0.5 * (1.0 - 1.0 / overrun.max(1.0))).clamp(MIN_CUT, MAX_CUT);
        if let Some((at, before)) = self.restored.take() {
            if now - at < BOUNCE_SECONDS {
                self.target = self.target.min(before);
                self.restore_hold = (self.restore_hold * 2.0).min(MAX_RESTORE_SECONDS);
            }
        }
        // A sliver above the floor is not worth another round.
        if self.target < MIN_CUT { self.target = 0.0; }
        self.restore_step = RESTORE_STEP;
        self.restart_window(now);
    }

    fn restore(&mut self, now: f64) {
        if self.restored.is_some() {
            self.restore_step = (self.restore_step + 0.5 * RESTORE_STEP).min(MAX_RESTORE_STEP);
            self.restore_hold = (self.restore_hold * 0.5).max(RESTORE_SECONDS);
        }
        self.restored = Some((now, self.target));
        self.target += self.restore_step;
        if self.target > 1.0 - MIN_CUT { self.target = 1.0; }
        self.restart_window(now);
    }

    /// Measure afresh from `from` on (seconds).
    fn restart_window(&mut self, from: f64) {
        self.window_from = from;
        self.over_since = None;
        self.under_since = None;
    }

    /// Start over at full effects: what an earlier scene or pick cost says nothing about this one.
    /// The beat stays.
    pub fn reset(&mut self) {
        (self.fx, self.target) = (1.0, 1.0);
        self.restored = None;
        self.restore_step = RESTORE_STEP;
        self.restore_hold = RESTORE_SECONDS;
        self.restart_window(self.last_time.unwrap_or(f64::NEG_INFINITY));
    }

    /// New render targets at `now`: the next frames are not measured, and the ones after count
    /// afresh.
    pub fn settle(&mut self, now: f64) {
        self.settle_until = now + SETTLE_SECONDS;
        self.restart_window(self.settle_until);
    }

    /// Hold the quality at `fx` whatever the frames cost (comparisons, a host's own choice);
    /// `None` hands it back to the governor from there.
    pub fn hold(&mut self, fx: Option<f32>) {
        self.held = fx.map(|q| if q.is_finite() { q.clamp(0.0, 1.0) } else { 1.0 });
        if let Some(q) = self.held { (self.fx, self.target) = (q, q); }
        self.restored = None;
        self.restart_window(self.last_time.unwrap_or(f64::NEG_INFINITY));
    }

    /// The display's refresh, where the platform says it (a headset): the beat is not learned.
    pub fn set_refresh_hz(&mut self, hz: f32) {
        if !hz.is_finite() || hz <= 1.0 || self.beat.told && self.beat.hz == hz as f64 { return; }
        self.beat.hz = hz as f64;
        self.beat.told = true;
        self.restart_window(self.last_time.unwrap_or(f64::NEG_INFINITY));
    }

    /// The effects quality this frame renders with, 1 for everything the tier asks.
    pub fn fx_quality(&self) -> f32 {
        self.fx
    }

    /// The quality [`Self::fx_quality`] glides to.
    pub fn fx_target(&self) -> f32 {
        self.target
    }

    /// The smoothed time between frames, in milliseconds.
    pub fn frame_ms(&self) -> f64 {
        self.frame_ms
    }

    /// The display refresh the governor aims at, in Hz.
    pub fn refresh_hz(&self) -> f64 {
        self.beat.hz
    }

    /// The cut and restore lines for the current cost and beat, in milliseconds.
    fn lines(&self) -> (f32, f32) {
        self.cost.lines(self.beat.ms() as f32)
    }

    /// The p90 frame cost the governor decides on, once it has seen enough frames.
    pub fn p90_ms(&self) -> Option<f32> {
        self.p90
    }

    /// The cost the p90 above is a time of, and the target it is held to (its cut line), in
    /// milliseconds.
    pub fn measure(&self) -> (FrameCost, f32) {
        (self.cost, self.lines().0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEAT_60: f64 = 1.0 / 60.0;
    const BEAT_120: f64 = 1.0 / 120.0;

    /// `frames` frames `interval` seconds apart, each taking `gpu` seconds of GPU time.
    fn run(g: &mut Thermometer, t: &mut f64, frames: usize, interval: f64, gpu: Option<f64>) {
        for _ in 0..frames {
            *t += interval;
            g.frame(*t, false, gpu);
        }
    }

    /// Seconds of frames `interval` apart until `done`, or `None` within `limit` seconds.
    fn until(g: &mut Thermometer, t: &mut f64, limit: f64, interval: f64, gpu: Option<f64>, done: impl Fn(&Thermometer) -> bool) -> Option<f64> {
        let start = *t;
        while *t - start < limit {
            run(g, t, 1, interval, gpu);
            if done(g) {
                return Some(*t - start);
            }
        }
        None
    }

    #[test]
    fn ten_fps_reaches_the_floor_within_two_and_a_half_seconds_and_glides_there() {
        for gpu in [None, Some(0.100)] {
            let mut g = Thermometer::default();
            let mut t = 0.0;
            let mut was = 1.0;
            let start = t;
            while g.fx_quality() > 0.0 && t - start < 5.0 {
                run(&mut g, &mut t, 1, 0.1, gpu);
                let fx = g.fx_quality();
                assert!(fx <= was && was - fx <= CUT_RATE * 0.1 + 1e-4, "{gpu:?}: {was} -> {fx} jumped");
                was = fx;
            }
            assert!(t - start <= 2.5, "{gpu:?}: {:.1} s to the floor", t - start);
            run(&mut g, &mut t, 200, 0.1, gpu);
            assert_eq!(g.fx_quality(), 0.0, "{gpu:?}: it stays while the frames stay slow");
        }
    }

    /// A scene whose cost falls with the quality settles where it fits, and holds there.
    #[test]
    fn a_heavy_scene_settles_within_seconds_and_does_not_oscillate() {
        for measured in [true, false] {
            let mut g = Thermometer::default();
            let mut t = 0.0;
            let mut turns = Vec::new();
            let mut was = g.fx_target();
            while t < 60.0 {
                // 100 ms at full effects, 9 ms with none.
                let cost = 0.009 + 0.091 * (g.fx_quality() as f64).powi(2);
                let beats = (cost / BEAT_60).ceil();
                run(&mut g, &mut t, 1, beats * BEAT_60, measured.then_some(cost));
                if g.fx_target() != was {
                    turns.push((t, g.fx_target()));
                    was = g.fx_target();
                }
            }
            let settled = turns.iter().position(|&(_, q)| 0.009 + 0.091 * (q as f64).powi(2) < BEAT_60).map(|i| turns[i].0);
            assert!(settled.is_some_and(|s| s <= 2.5), "measured {measured}: {turns:?}");
            let late = turns.iter().filter(|(at, _)| *at > 30.0).count();
            assert!(late <= 4, "measured {measured}: the waits between tries grow: {turns:?}");
        }
    }

    #[test]
    fn a_lone_spike_or_short_burst_never_cuts() {
        for (interval, gpu) in [(BEAT_60, None), (BEAT_60, Some(0.006)), (BEAT_120, Some(0.004))] {
            let mut g = Thermometer::default();
            let mut t = 0.0;
            run(&mut g, &mut t, 240, interval, gpu);
            for spike in [0.120, 0.3, 0.9] {
                run(&mut g, &mut t, 1, spike, gpu.map(|_| spike));
                run(&mut g, &mut t, 240, interval, gpu);
                assert_eq!(g.fx_target(), 1.0, "{interval}: a {spike} s spike cut");
            }
            // A quarter second of 20 ms frames (an explosion, a burst of shader work).
            run(&mut g, &mut t, 12, 0.020, gpu.map(|_| 0.020));
            run(&mut g, &mut t, 360, interval, gpu);
            assert_eq!(g.fx_target(), 1.0, "{interval}: a burst cut");
        }
    }

    #[test]
    fn a_slight_overrun_cuts_a_sliver_and_a_severe_one_much_more() {
        let first = |ms: f64| {
            let mut g = Thermometer::default();
            let mut t = 0.0;
            until(&mut g, &mut t, 3.0, (ms / 1000.0).max(BEAT_60), Some(ms / 1000.0), |g| g.fx_target() < 1.0).unwrap();
            1.0 - g.fx_target()
        };
        assert!((first(14.0) - MIN_CUT).abs() < 1e-4);
        assert!(first(20.0) > 2.0 * MIN_CUT);
        assert!(first(100.0) > 0.35);
    }

    #[test]
    fn paused_frames_and_garbage_are_not_measured() {
        let mut g = Thermometer::default();
        let mut t = 0.0;
        for _ in 0..600 {
            t += 0.5;
            g.frame(t, true, None);
        }
        assert_eq!(g.fx_target(), 1.0, "loading stalls never cut");
        run(&mut g, &mut t, 120, BEAT_60, Some(0.004));
        for bad in [f64::NAN, f64::INFINITY, -5.0, 0.0] {
            run(&mut g, &mut t, 1, BEAT_60, Some(bad));
        }
        run(&mut g, &mut t, 120, BEAT_60, Some(0.004));
        assert_eq!(g.fx_target(), 1.0);
        assert!(g.p90_ms().is_some_and(f32::is_finite));
    }

    #[test]
    fn frames_on_the_displays_beat_never_cut_whatever_its_rate() {
        // A paced frame arrives once a beat however light it was: 16.7 ms between frames at
        // 60 Hz is no overrun, though it is over the 80% target.
        for hz in [60.0, 120.0] {
            let beat = 1.0 / hz;
            let mut g = Thermometer::default();
            let mut t = 0.0;
            run(&mut g, &mut t, 600, beat, None);
            assert_eq!((g.fx_target(), g.refresh_hz()), (1.0, hz), "{hz} Hz, no GPU time");
            run(&mut g, &mut t, 600, beat, Some(beat * 0.5));
            assert_eq!(g.fx_target(), 1.0, "{hz} Hz, GPU busy half the beat");
            let (cost, target) = g.measure();
            assert!(cost == FrameCost::Gpu && (target as f64 - beat * 800.0).abs() < 0.01, "{hz} Hz: {cost:?} {target}");
            run(&mut g, &mut t, 240, beat, Some(beat * 0.95));
            assert!(g.fx_target() < 1.0, "{hz} Hz: a GPU busy for nearly every beat thins the effects");
        }
    }

    #[test]
    fn a_120_hz_display_is_learned_from_light_frames_and_held_while_the_gpu_falls_behind() {
        let mut g = Thermometer::default();
        let mut t = 0.0;
        // The loading card and the first light frames come at the display's 8.3 ms.
        let learned = until(&mut g, &mut t, 3.0, BEAT_120, Some(0.002), |g| g.refresh_hz() == 120.0);
        assert!(learned.is_some_and(|s| s <= 1.5), "a 120 Hz display reads as one within a second and a half: {learned:?}");
        assert!((g.measure().1 - 6.667).abs() < 0.01, "the target is 80% of 8.33 ms");
        // A heavy scene: the GPU needs 12 ms, so frames come every second beat. That is the GPU
        // falling behind 120 Hz, not a 60 Hz display: the governor keeps aiming at 120.
        run(&mut g, &mut t, 600, 2.0 * BEAT_120, Some(0.012));
        assert_eq!(g.refresh_hz(), 120.0, "a GPU-bound stretch never lowers the beat");
        assert!(g.fx_target() < 0.6, "it cuts toward 120 FPS: {}", g.fx_target());
        // A 60 Hz display never shows a quarter of its frames faster than its beat.
        let mut slow = Thermometer::default();
        let mut t = 0.0;
        for i in 0..1200 {
            // Timing jitter: alternating early and late frames around 16.7 ms.
            t += BEAT_60 + if i % 2 == 0 { -0.0015 } else { 0.0015 };
            slow.frame(t, false, Some(0.003));
        }
        assert_eq!(slow.refresh_hz(), 60.0);
    }

    #[test]
    fn a_window_moved_to_a_60_hz_display_slows_the_beat_only_on_sustained_light_frames() {
        let mut g = Thermometer::default();
        let mut t = 0.0;
        run(&mut g, &mut t, 240, BEAT_120, Some(0.002));
        assert_eq!(g.refresh_hz(), 120.0);
        // A few seconds of 16.7 ms frames with GPU headroom: not yet.
        run(&mut g, &mut t, 180, BEAT_60, Some(0.002));
        assert_eq!(g.refresh_hz(), 120.0, "three seconds is a lull, not a new display");
        let slowed = until(&mut g, &mut t, 12.0, BEAT_60, Some(0.002), |g| g.refresh_hz() == 60.0);
        assert!(slowed.is_some(), "a light view paced at 60 Hz for long is a 60 Hz display");
        assert_eq!(g.fx_target(), 1.0, "and nothing was cut on the way");
    }

    #[test]
    fn a_told_refresh_sets_the_budget_and_is_not_learned_over() {
        let level = |hz: f32| {
            let mut g = Thermometer::default();
            let mut t = 0.0;
            g.set_refresh_hz(hz);
            run(&mut g, &mut t, 300, 1.0 / hz as f64, Some(0.012));
            assert_eq!(g.refresh_hz(), hz as f64);
            g.fx_target()
        };
        assert_eq!(level(60.0), 1.0, "12 ms is comfortable at 60 Hz");
        assert!(level(72.0) < 1.0, "and over a 72 Hz headset's budget");
    }

    #[test]
    fn late_frames_at_45_fps_thin_effects_and_frames_on_the_beat_bring_them_back() {
        // A browser measures no GPU time: the governor sees how late each frame came on 60 Hz.
        let mut g = Thermometer::default();
        let mut t = 0.0;
        let fps45 = 1.0 / 45.0;
        let first = until(&mut g, &mut t, 3.0, fps45, None, |g| g.fx_target() < 1.0);
        assert!(first.is_some_and(|s| s <= 1.2), "5.6 ms late a frame cuts within about a second: {first:?}");
        let (cost, target) = g.measure();
        assert!(cost == FrameCost::Late && (target - 2.5).abs() < 1e-3, "15% of the 60 Hz beat: {cost:?} {target}");
        let mut was = g.fx_target();
        let start = t;
        while t - start < 25.0 {
            run(&mut g, &mut t, 1, fps45, None);
            assert!(g.fx_target() <= was, "a steady 45 FPS never brings effects back");
            was = g.fx_target();
        }
        assert_eq!((g.fx_target(), g.refresh_hz()), (0.0, 60.0));
        // 55 FPS is 1.5 ms late a frame: under the cut line, over the restore line.
        run(&mut g, &mut t, 330, 1.0 / 55.0, None);
        assert_eq!(g.fx_target(), 0.0);
        let back = until(&mut g, &mut t, 4.0, BEAT_60, None, |g| g.fx_target() > 0.0);
        assert!(back.is_some_and(|s| (2.0..=2.8).contains(&s)), "60 FPS restores after the hold: {back:?}");
        let whole = until(&mut g, &mut t, 30.0, BEAT_60, None, |g| g.fx_quality() == 1.0);
        assert!(whole.is_some(), "and then the rest, one hold each");
    }

    #[test]
    fn a_gpu_falling_behind_a_120_hz_display_keeps_the_beat_without_gpu_time() {
        let mut g = Thermometer::default();
        let mut t = 0.0;
        let learned = until(&mut g, &mut t, 3.0, BEAT_120, None, |g| g.refresh_hz() == 120.0);
        assert!(learned.is_some(), "light frames teach 120 Hz without GPU time too");
        // Frames two and three beats apart (48 FPS): the fastest quarter reads as 60 Hz, but the
        // slowest tenth keeps no 60 Hz beat.
        for i in 0..1000 {
            t += if i % 2 == 0 { 2.0 * BEAT_120 } else { 3.0 * BEAT_120 };
            g.frame(t, false, None);
        }
        assert_eq!(g.refresh_hz(), 120.0, "48 FPS on a 120 Hz display is the GPU falling behind");
        run(&mut g, &mut t, 800, 3.0 * BEAT_120, None);
        assert_eq!((g.refresh_hz(), g.fx_target()), (120.0, 0.0), "40 FPS too, and it cuts toward 120");
        // Every frame on a 60 Hz beat for long, measured or not, is a 60 Hz display.
        let slowed = until(&mut g, &mut t, 14.0, BEAT_60, None, |g| g.refresh_hz() == 60.0);
        assert!(slowed.is_some(), "frames that keep a slower beat cleanly slow it");
    }

    /// Frames `interval` seconds apart for `seconds`, read off a clock in whole milliseconds.
    fn whole_ms(g: &mut Thermometer, t: &mut f64, seconds: f64, interval: f64) {
        let start = *t;
        while *t - start < seconds {
            *t += interval;
            g.frame((*t * 1000.0).floor() / 1000.0, false, None);
        }
    }

    #[test]
    fn a_clock_in_whole_milliseconds_neither_cuts_frames_on_the_beat_nor_holds_effects_back() {
        // A browser's clock: frames on a 120 Hz beat read 8 or 9 ms apart, up to 0.67 ms late.
        for hz in [60.0, 120.0, 240.0] {
            let beat = 1.0 / hz;
            let mut g = Thermometer::default();
            let mut t = 0.0;
            whole_ms(&mut g, &mut t, 6.0, beat);
            assert_eq!((g.refresh_hz(), g.fx_target()), (hz, 1.0), "{hz} Hz on the beat");
            whole_ms(&mut g, &mut t, 2.0, 2.0 * beat);
            assert!(g.fx_target() < 1.0, "{hz} Hz: every other beat missed cuts");
            whole_ms(&mut g, &mut t, 24.0, beat);
            assert_eq!(g.fx_quality(), 1.0, "{hz} Hz: back on the beat, the effects come back");
        }
    }

    #[test]
    fn effects_the_gpu_cannot_hold_wait_longer_each_time_they_are_cut_again() {
        let mut g = Thermometer::default();
        let mut t = 0.0;
        run(&mut g, &mut t, 240, BEAT_120, Some(0.004));
        // A pass that only fits below 0.9: it costs 7.5 ms on, 4.5 ms off, against 6.67 and 5.
        let mut cuts = Vec::new();
        let mut was = g.fx_target();
        let start = t;
        while t - start < 60.0 {
            let gpu = Some(if g.fx_quality() > 0.9 { 0.0075 } else { 0.0045 });
            run(&mut g, &mut t, 1, BEAT_120, gpu);
            if g.fx_target() < was { cuts.push(t - start); }
            was = g.fx_target();
        }
        let gaps: Vec<f64> = cuts.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(cuts.len() <= 8, "{cuts:?}");
        assert!(gaps.last().unwrap() > &12.0, "the waits between tries grow: {gaps:?}");
    }

    #[test]
    fn frames_right_after_new_targets_are_not_measured() {
        let mut g = Thermometer::default();
        let mut t = 0.0;
        run(&mut g, &mut t, 120, BEAT_60, Some(0.004));
        let steady = g.p90_ms();
        assert!(steady.is_some());
        g.settle(t);
        run(&mut g, &mut t, 25, BEAT_60, Some(0.050));
        assert_eq!(g.p90_ms(), steady, "building targets is not the picture's cost");
        run(&mut g, &mut t, 120, BEAT_60, Some(0.004));
        assert_eq!(g.fx_target(), 1.0);
    }

    #[test]
    fn a_held_quality_stands_until_it_is_released() {
        let mut g = Thermometer::default();
        let mut t = 0.0;
        g.hold(Some(0.5));
        run(&mut g, &mut t, 300, 0.05, None);
        assert_eq!((g.fx_quality(), g.fx_target()), (0.5, 0.5));
        g.hold(None);
        run(&mut g, &mut t, 60, 0.05, None);
        assert!(g.fx_target() < 0.5, "the governor goes on from there");
        g.reset();
        assert_eq!(g.fx_quality(), 1.0);
    }
}
