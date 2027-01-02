//! `Bounded -> Full` in a live desktop run. The PC sampler looks at the program's threads a few
//! times a second; a bounded function whose code keeps a real share of a CPU is built once more in
//! full on a compile worker and takes its slot like any upgrade, and the app's store gets the
//! build with the run's others, so the next launch starts with it. The program has no counters: an
//! idle one costs the looks alone. Tests, checks, precompiles and sealed images never promote.

use super::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The time between two looks at the program's threads.
pub(super) const LOOK_MS: u64 = SETTLED_MS;
/// A function is judged over this long, and promoted by two judgements in a row.
const WINDOW: Duration = Duration::from_secs(2);
/// The part of one CPU a function's own code (with what it copied) takes to be worth a build.
const SHARE: f64 = 0.08;
/// Builds of one function that a busy moment may undo.
const TRIES: u8 = 4;

/// Set by the driver before the program starts.
pub fn set_promotes(on: bool) {
    PROMOTES.store(on, Ordering::Release);
}

pub(super) fn on() -> bool {
    PROMOTES.load(Ordering::Acquire)
}

/// Whether this run builds slot `id` in full though its source does not ask for it.
pub(super) fn promoted(u: &Unit, id: u32) -> bool {
    u.fns[id as usize].is_promoted(Ordering::Acquire)
}

/// Whether `up` is the runtime's unit of a run that goes on. A build registers itself in
/// `TIER_ACTIVE` and then asks this in an owner turn: once told yes, the unit stays until the build
/// leaves `TIER_ACTIVE`.
///
/// SAFETY of every read of the unit a promotion makes: `Unit::drop` sets `TIER_STOP`, then waits
/// until `TIER_ACTIVE` is empty, and only then frees. Both sides take TIER_ACTIVE's lock, so either the
/// drop finds the build there and waits, or the build registered later and finds `TIER_STOP` set
/// here. An owner that drops the unit itself waits for nobody: the end of a run and `retire_unit` have
/// drained the compile jobs by then, of which the build is one, and take `UNIT` with them. A later
/// unit at the same address is a unit all the same.
pub(super) fn lives(up: *mut Unit) -> bool {
    !up.is_null() && runtime_unit() == up && !TIER_STOP.load(Ordering::SeqCst)
}

/// A build in full took its slot.
pub(super) fn note(up: *mut Unit, id: u32) {
    if tier1_trace() {
        // SAFETY: `lives`, for a caller registered in `TIER_ACTIVE`.
        let name = owner::publish(|| lives(up).then(|| unsafe { (*up).display_name(id).into_owned() }));
        if let Some(name) = name { eprintln!("relax: hot, built in full: {name}"); }
    }
}

/// A build in full of one function, as the sampler asks the compile queue for it
/// (`queue::Job::Promote`). It reads the outcome here and never waits for it.
pub(super) struct Ask {
    /// The unit's address: the build reads the unit only after `lives`.
    pub(super) unit: usize,
    pub(super) id: u32,
    state: AtomicU8,
}

/// No worker has it yet.
const QUEUED: u8 = 0;
/// A worker has it: what a build that panicked leaves.
const BUILDING: u8 = 1;
/// The moment was not one to start a build.
const LATER: u8 = 2;
/// Installed, or undone by a busy moment.
const BUILT: u8 = 3;
/// No build of it can take its slot.
const REFUSED: u8 = 4;

/// Builds what `ask` names, on a compile worker that has registered the slot in `TIER_ACTIVE`.
pub(super) fn run(ask: &Ask) {
    ask.state.store(BUILDING, Ordering::Release);
    // SAFETY: the worker registered the slot before this and holds it until the job ends. The unit
    // was the runtime's when the sampler named it.
    let end = match unsafe { aot_opt::promote_full(ask.unit as *mut Unit, ask.id) } {
        None => LATER,
        Some(true) => BUILT,
        Some(false) => REFUSED,
    };
    ask.state.store(end, Ordering::Release);
}

/// The CPU time of a window by function, and which had enough of it in the window before.
#[derive(Default)]
struct Judge {
    held: HashSet<u32>,
}

impl Judge {
    /// The CPU time in ms that is worth a build in a window of `window`.
    fn least(&self, window: Duration) -> u64 {
        (window.as_secs_f64() * 1000.0 * SHARE).ceil() as u64
    }

    /// Ends a window of `window`, in which each function had this CPU time: those to promote.
    fn close(&mut self, window: Duration, cpu_ms: &HashMap<u32, u64>) -> Vec<u32> {
        let least = self.least(window);
        let now: HashSet<u32> = cpu_ms.iter().filter(|(_, &ms)| ms >= least).map(|(&id, _)| id).collect();
        let mut out: Vec<u32> = now.intersection(&self.held).copied().collect();
        out.sort_unstable_by_key(|id| (std::cmp::Reverse(cpu_ms[id]), *id));
        self.held = now;
        out
    }
}

/// The sampler thread's part: it judges and asks. The compile workers build, one function at a time.
pub(super) struct Promoter {
    samples: Vec<os::sample::Sample>,
    began: Instant,
    window: Duration,
    judge: Judge,
    /// The unit the fields below are about.
    unit: usize,
    /// How often each function was built; TRIES: it is left as it is.
    tries: HashMap<u32, u8>,
    /// What the last window calls for, the hottest first.
    hot: VecDeque<u32>,
    asked: Option<Arc<Ask>>,
}

impl Promoter {
    pub(super) fn new() -> Self {
        Self { samples: Vec::new(), began: Instant::now(), window: WINDOW, judge: Judge::default(), unit: 0,
            tries: HashMap::new(), hot: VecDeque::new(), asked: None }
    }

    /// Takes a batch of samples and asks for the next build they call for.
    pub(super) fn note(&mut self, samples: &[os::sample::Sample]) {
        if let Some(ask) = self.next(samples) { queue::push(queue::Job::Promote(ask), wall_ns()); }
    }

    fn next(&mut self, samples: &[os::sample::Sample]) -> Option<Arc<Ask>> {
        self.samples.extend_from_slice(samples);
        let window = self.began.elapsed();
        if window >= self.window { self.close(window); }
        if !self.settled() { return None; }
        let id = loop {
            let id = self.hot.pop_front()?;
            if self.tries.get(&id) != Some(&TRIES) { break id; }
        };
        let ask = crate::zone_alloc::kept_with(|| Arc::new(Ask { unit: self.unit, id, state: AtomicU8::new(QUEUED) }));
        self.asked = Some(ask.clone());
        Some(ask)
    }

    /// Ends a window: the functions to build in full are those it and the one before found hot.
    fn close(&mut self, window: Duration) {
        self.began = Instant::now();
        let mut cpu: HashMap<u32, u64> = HashMap::new();
        if !self.samples.is_empty() {
            let unit = owner::publish(|| {
                let up = runtime_unit();
                // SAFETY: the owner keeps the runtime's unit through this turn.
                if let Some(u) = unsafe { up.as_ref() } {
                    for s in &self.samples {
                        if let Some(id) = u.find_fn(s.pc) { *cpu.entry(id).or_default() += u64::from(s.weight) * SAMPLE_MS; }
                    }
                    let least = self.judge.least(window);
                    cpu.retain(|&id, ms| *ms >= least && aot_opt::runs_bounded(u, id));
                }
                up as usize
            });
            self.samples.clear();
            if unit != self.unit {
                self.unit = unit;
                self.tries.clear();
                self.judge = Judge::default();
            }
        }
        self.hot = self.judge.close(window, &cpu).into();
    }

    /// Whether the build asked for last is over. Counts it.
    fn settled(&mut self) -> bool {
        let Some(ask) = &self.asked else { return true };
        // The queue lets go of a job after its last word.
        let gone = Arc::strong_count(ask) == 1;
        std::sync::atomic::fence(Ordering::Acquire);
        let end = ask.state.load(Ordering::Acquire);
        if !gone && matches!(end, QUEUED | BUILDING) { return false; }
        if ask.unit == self.unit {
            match end {
                BUILT => *self.tries.entry(ask.id).or_default() += 1,
                // (or it panicked)
                REFUSED | BUILDING => { self.tries.insert(ask.id, TRIES); }
                _ => {}
            }
        }
        self.asked = None;
        true
    }
}

/// What two windows of a program that only ran the code at `pc` ask for.
#[cfg(test)]
fn sampled(pc: u64) -> Option<Arc<Ask>> {
    let mut promoter = Promoter { window: Duration::ZERO, ..Promoter::new() };
    // (a sample's weight is of 2 ms: any share of a window this short)
    let mut next = || promoter.next(&[os::sample::Sample { pc, weight: 1000 }]);
    assert!(next().is_none(), "one window promotes nothing");
    next()
}

/// Two windows of a program that only ran the code at `pc`, and the build they ask for, here.
#[cfg(all(test, not(feature = "makepados")))]
pub(crate) fn promote_at(pc: u64) {
    let Some(ask) = sampled(pc) else { return };
    let _z = crate::zone_alloc::compiler_thread();
    ensure_altstack();
    let _active = TierActive::enter(ask.id);
    run(&ask);
}

/// `promote_at` by the compile queue. Whether anything was asked for.
#[cfg(test)]
pub(crate) fn promote_queued(pc: u64) -> bool {
    let Some(ask) = sampled(pc) else { return false };
    queue::push(queue::Job::Promote(ask.clone()), wall_ns());
    let began = Instant::now();
    while Arc::strong_count(&ask) != 1 {
        assert!(began.elapsed() < Duration::from_secs(60), "no worker took the promotion: {:?}", queue_view(8));
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_function_is_promoted_by_two_windows_of_a_real_share() {
        let mut judge = Judge::default();
        let window = Duration::from_secs(2);
        let cpu = |rows: &[(u32, u64)]| rows.iter().copied().collect::<HashMap<_, _>>();
        // 160 ms of 2 s is the share; 3 is a burst, 4 is never there for long
        assert!(judge.close(window, &cpu(&[(1, 900), (2, 170), (3, 2000), (4, 100)])).is_empty());
        assert_eq!(judge.close(window, &cpu(&[(1, 700), (2, 1100), (4, 100)])), [2, 1], "the hottest first");
        assert!(judge.close(window, &cpu(&[(3, 2000)])).is_empty(), "3 was away for a window");
        assert!(judge.close(window, &cpu(&[])).is_empty());
        assert!(judge.close(window, &cpu(&[(3, 2000)])).is_empty());
        // a stretched window asks for as much of the CPU
        assert!(judge.close(3 * window, &cpu(&[(3, 400)])).is_empty());
    }

    /// The runs of a process each decide for themselves whether they sample.
    #[test]
    fn sampling_follows_the_run_that_promotes() {
        isolated_test!(sampling_follows_the_run_that_promotes);
        assert!(!samples_wanted() && !sampling_on());
        for on in [true, false, true] {
            set_promotes(on);
            assert_eq!(sampling_on(), on);
        }
    }

    #[test]
    fn a_promoter_asks_for_one_build_at_a_time_and_counts_its_end() {
        let mut p = Promoter { window: Duration::from_secs(3600), ..Promoter::new() };
        p.hot = [1, 2, 3, 4, 1].into();
        let first = p.next(&[]).unwrap();
        assert!(first.id == 1 && p.next(&[]).is_none(), "one at a time");
        first.state.store(BUILDING, Ordering::Release);
        assert!(p.next(&[]).is_none());
        first.state.store(REFUSED, Ordering::Release);
        let second = p.next(&[]).unwrap();
        second.state.store(BUILT, Ordering::Release);
        let third = p.next(&[]).unwrap();
        assert_eq!((second.id, third.id, p.tries.get(&1), p.tries.get(&2)), (2, 3, Some(&TRIES), Some(&1)));
        // the queue dropped one unbuilt, a build panicked
        drop(third);
        let fourth = p.next(&[]).unwrap();
        assert_eq!((fourth.id, p.tries.get(&3)), (4, None));
        fourth.state.store(BUILDING, Ordering::Release);
        drop(fourth);
        assert!(p.next(&[]).is_none(), "1 is left as it is");
        assert_eq!(p.tries.get(&4), Some(&TRIES));
    }
}
