//! Policy for giving clean file pages back when memory runs out: the marks, the clock that finds
//! idle pages, what refaults say about it, and when to stop. No lock, no allocation, no page
//! table: the kernel supplies those.
#![forbid(unsafe_code)]

/// Leaves one slice looks at while the mappings are locked.
pub const SLICE_LEAVES: u64 = 64;
/// Windows the ageing hand keeps ahead of the evicting one: what a page has to be touched again.
const SPREAD: u64 = 64;
/// The most one out-of-memory run frees before the fault that needs one frame goes on.
const OOM_GOAL: u64 = 1024;

/// Free-frame marks, as shares of managed RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watermarks {
    /// Ordinary allocations stop here.
    pub reserve: u64,
    /// Reclaim is wanted below this,
    pub low: u64,
    /// and ends here.
    pub high: u64,
}

impl Watermarks {
    pub const fn of(total: u64, reserve: u64) -> Self {
        Self { reserve, low: reserve + total / 12, high: reserve + total / 10 }
    }

    /// Whether an ordinary allocation of `want` frames leaves the reserve whole.
    pub const fn admits(reserve: u64, free: u64, want: u64) -> bool {
        match want.checked_add(reserve) { Some(need) => free >= need, None => false }
    }

    /// How many frames to free, 0 at or above the low mark.
    pub const fn wanted(&self, free: u64) -> u64 {
        if free >= self.low { 0 } else { self.high - free }
    }

    /// What a run on a failed allocation frees: a batch, so the next faults do not each start one.
    pub fn oom_goal(&self, free: u64) -> u64 {
        self.wanted(free).clamp(1, OOM_GOAL)
    }
}

/// A run of at most [`SLICE_LEAVES`] pages inside one mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window { pub base: u64, pub len: u64 }

impl Window {
    /// The windows of `[base, base + len)` start at multiples of `bytes`, and at its own start.
    pub fn count(base: u64, len: u64, bytes: u64) -> u64 {
        if len == 0 { 0 } else { (base + (len - 1)) / bytes - base / bytes + 1 }
    }

    /// The first window of `[base, base + len)` that starts at or after `from`, or holds it.
    pub fn at(base: u64, len: u64, bytes: u64, from: u64) -> Option<Self> {
        let end = base + len;
        let at = base.max(from);
        (at < end).then(|| Self { base: at, len: (at / bytes + 1).saturating_mul(bytes).min(end) - at })
    }
}

/// What one slice does: look at `evict` first, then age `age`, so a page both name is judged by
/// what happened since it was last aged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Step { pub evict: Option<Window>, pub age: Option<Window> }

/// Two hands over the address space. The front one clears each page's accessed flag. The back one
/// follows and takes the pages nobody touched in between.
#[derive(Clone, Copy, Debug)]
pub struct Clock { front: u64, back: u64, lead: u64 }

impl Clock {
    pub const fn new() -> Self { Self { front: 0, back: 0, lead: 0 } }

    /// `windows`: how many there are now. `next(va)`: the first one at or after `va`. `any`: the
    /// back hand takes pages in use too, so the front one rests.
    pub fn step(&mut self, windows: u64, any: bool, next: impl Fn(u64) -> Option<Window>) -> Step {
        let advance = |hand: &mut u64| {
            let w = next(*hand).or_else(|| next(0))?;
            *hand = w.base + w.len;
            Some(w)
        };
        if any { return Step { evict: advance(&mut self.back), age: None }; }
        let evict = if self.lead < (windows / 2).clamp(1, SPREAD) { self.lead += 1; None } else { advance(&mut self.back) };
        Step { evict, age: advance(&mut self.front) }
    }
}

impl Default for Clock {
    fn default() -> Self { Self::new() }
}

/// What one slice found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Slice {
    /// The windows that may be evicted from now, 0 when there are none or reclaim is suspended.
    pub windows: u64,
    pub evicted: u64,
}

/// Runs slices until `goal` pages went, and returns how many did. Idle pages go first. Only when
/// two whole laps found none does a last lap take pages in use, so while a page can be evicted at
/// all the result is not 0. Ends after three laps and a bit whatever other threads do.
pub fn run(goal: u64, mut slice: impl FnMut(bool) -> Slice) -> u64 {
    let (mut evicted, mut steps, mut any) = (0, 0, false);
    loop {
        let s = slice(any);
        evicted += s.evicted;
        steps += 1;
        if evicted >= goal || s.windows == 0 { return evicted; }
        if steps >= if any { s.windows } else { 2 * s.windows + SPREAD } {
            if any || evicted != 0 { return evicted; }
            (any, steps) = (true, 0);
        }
    }
}

/// Whether an allocation that failed is worth another try after a run.
#[derive(Debug, Default)]
pub struct Retry { rounds: u32, idle: u32 }

impl Retry {
    /// A thread that keeps losing its frames to others gives up after this many rounds: without
    /// progress of its own, or while evicted pages come straight back.
    const ROUNDS: u32 = 8;

    pub const fn new() -> Self { Self { rounds: 0, idle: 0 } }

    /// `evicted` by this thread's run; `free`: an ordinary allocation would find a frame now.
    pub fn again(&mut self, evicted: u64, free: bool, thrashing: bool) -> bool {
        self.rounds += 1;
        if evicted == 0 {
            self.idle += 1;
            return free && self.idle <= Self::ROUNDS;
        }
        !(thrashing && self.rounds > Self::ROUNDS)
    }
}

/// Whether evicted pages come straight back: more than half of the recent ones did.
#[derive(Clone, Copy, Debug, Default)]
pub struct Thrash { evicted: u64, refaulted: u64 }

impl Thrash {
    const WINDOW: u64 = 4096;
    /// Fewer evictions than this say nothing.
    const MIN: u64 = 256;

    pub const fn new() -> Self { Self { evicted: 0, refaulted: 0 } }

    pub fn evicted(&mut self, pages: u64) {
        self.evicted += pages;
        while self.evicted >= Self::WINDOW {
            self.evicted /= 2;
            self.refaulted /= 2;
        }
    }

    pub fn refaulted(&mut self, pages: u64) { self.refaulted += pages; }

    pub fn thrashing(&self) -> bool {
        self.evicted >= Self::MIN && self.refaulted > self.evicted / 2
    }
}

/// Remembers which file pages were evicted, one hashed bit each: a page that shares its bit with
/// an evicted one can count as a refault, so the counts are close, not exact.
pub struct Ghosts<const WORDS: usize>([u64; WORDS]);

impl<const WORDS: usize> Ghosts<WORDS> {
    pub const fn new() -> Self {
        assert!(WORDS.is_power_of_two());
        Self([0; WORDS])
    }

    fn slot(file: u64, page: u64) -> (usize, u64) {
        let hash = (file.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ page).wrapping_mul(0xff51_afd7_ed55_8ccd);
        let bit = (hash >> 32) as usize % (WORDS * 64);
        (bit / 64, 1 << (bit % 64))
    }

    pub fn evicted(&mut self, file: u64, page: u64) {
        let (word, bit) = Self::slot(file, page);
        self.0[word] |= bit;
    }

    /// Whether the page now read in was evicted before. It counts once.
    pub fn read_in(&mut self, file: u64, page: u64) -> bool {
        let (word, bit) = Self::slot(file, page);
        let was = self.0[word] & bit != 0;
        self.0[word] &= !bit;
        was
    }
}

impl<const WORDS: usize> Default for Ghosts<WORDS> {
    fn default() -> Self { Self::new() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    const PAGE: u64 = 16 << 10;
    const BYTES: u64 = SLICE_LEAVES * PAGE;

    /// Mappings of clean pages. Each resident page has its accessed flag.
    struct Model { maps: Vec<(u64, u64)>, pages: BTreeMap<u64, bool>, clock: Clock }

    impl Model {
        fn new(maps: &[(u64, u64)]) -> Self {
            let pages = maps.iter().flat_map(|&(base, len)| (base..base + len).step_by(PAGE as usize)).map(|va| (va, true)).collect();
            Self { maps: maps.to_vec(), pages, clock: Clock::new() }
        }

        fn slice(&mut self, any: bool, hot: impl Fn(u64) -> bool) -> Slice {
            let maps = &self.maps;
            let windows = maps.iter().map(|&(b, l)| Window::count(b, l, BYTES)).sum();
            let step = self.clock.step(windows, any, |from| {
                maps.iter().filter_map(|&(b, l)| Window::at(b, l, BYTES, from)).min_by_key(|w| w.base)
            });
            let mut evicted = 0;
            if let Some(w) = step.evict {
                assert!(w.len <= BYTES && maps.iter().any(|&(b, l)| w.base >= b && w.base + w.len <= b + l));
                self.pages.retain(|va, young| {
                    let gone = (w.base..w.base + w.len).contains(va) && (any || !*young);
                    evicted += u64::from(gone);
                    !gone
                });
            }
            if let Some(w) = step.age {
                for (_, young) in self.pages.range_mut(w.base..w.base + w.len) { *young = false; }
            }
            for (va, young) in &mut self.pages { *young |= hot(*va); }
            Slice { windows, evicted }
        }
    }

    #[test]
    fn marks_leave_the_reserve_to_fault_in() {
        let m = Watermarks::of(12_000, 256);
        assert_eq!((m.low, m.high), (1256, 1456));
        assert_eq!((m.wanted(1256), m.wanted(1255), m.wanted(0)), (0, 201, 1456));
        assert_eq!((m.oom_goal(5000), m.oom_goal(1255), m.oom_goal(0)), (1, 201, OOM_GOAL));
        assert!(Watermarks::admits(256, 257, 1) && !Watermarks::admits(256, 256, 1));
        assert!(!Watermarks::admits(256, u64::MAX, u64::MAX));
    }

    #[test]
    fn windows_cover_a_mapping_once() {
        for (base, len) in [(0, PAGE), (3 * PAGE, BYTES), (BYTES, 3 * BYTES), (5 * PAGE, 2 * BYTES + PAGE)] {
            let (mut at, mut n) = (base, 0);
            while let Some(w) = Window::at(base, len, BYTES, at) {
                assert!(w.base == at && w.len != 0 && w.len <= BYTES);
                at += w.len;
                n += 1;
            }
            assert_eq!((at, n), (base + len, Window::count(base, len, BYTES)));
        }
        assert_eq!(Window::count(PAGE, 0, BYTES), 0);
    }

    #[test]
    fn the_clock_takes_idle_pages_and_spares_those_in_use() {
        for maps in [&[(BYTES, PAGE)][..], &[(3 * PAGE, 5 * BYTES), (40 * BYTES, 200 * BYTES)]] {
            let mut m = Model::new(maps);
            let hot = |va: u64| va / PAGE % 4 == 3;
            let cold = m.pages.keys().filter(|&&va| !hot(va)).count() as u64;
            assert_eq!(run(cold, |any| { assert!(!any); m.slice(any, hot) }), cold);
            assert!(m.pages.keys().all(|&va| hot(va)));
        }
    }

    #[test]
    fn pages_in_use_go_only_when_nothing_is_idle() {
        let mut m = Model::new(&[(0, 10 * BYTES)]);
        let before = m.pages.len() as u64;
        let mut forced = false;
        let evicted = run(SLICE_LEAVES, |any| { forced |= any; m.slice(any, |_| true) });
        assert!(forced);
        assert_eq!((evicted, m.pages.len() as u64), (SLICE_LEAVES, before - SLICE_LEAVES));
    }

    #[test]
    fn a_run_ends_with_nothing_to_evict() {
        assert_eq!(run(1, |_| Slice::default()), 0, "no file mapped, or suspended");
        let mut m = Model::new(&[(0, 100 * BYTES)]);
        m.pages.clear();
        let mut slices = 0;
        assert_eq!(run(1, |any| { slices += 1; m.slice(any, |_| true) }), 0);
        assert!(slices <= 3 * 100 + SPREAD, "{slices}");
    }

    /// No frame is free and the reserve is spent. Every fault gets a frame or an answer, and a
    /// rival that takes each freed frame cannot keep one waiting.
    #[test]
    fn a_failed_allocation_ends_without_waiting() {
        let mut m = Model::new(&[(0, PAGE), (BYTES, PAGE), (2 * BYTES, PAGE)]);
        let mut served = 0;
        loop {
            let mut retry = Retry::new();
            let evicted = run(1, |any| m.slice(any, |_| true));
            if !retry.again(evicted, false, false) { break; }
            served += 1;
        }
        assert_eq!((served, m.pages.len()), (3, 0), "every clean page served a fault, then it failed");

        // The rival reads the evicted pages back at once.
        let (mut retry, mut thrash, mut rounds) = (Retry::new(), Thrash::new(), 0);
        loop {
            thrash.evicted(64);
            thrash.refaulted(64);
            rounds += 1;
            if !retry.again(64, false, thrash.thrashing()) { break; }
        }
        assert_eq!(rounds, Retry::ROUNDS + 1);
        // Others free frames and take them again.
        let mut retry = Retry::new();
        assert_eq!((0..100).take_while(|_| retry.again(0, true, false)).count() as u32, Retry::ROUNDS);
    }

    #[test]
    fn thrash_needs_most_of_the_evicted_pages_back() {
        let mut t = Thrash::new();
        t.evicted(100);
        t.refaulted(100);
        assert!(!t.thrashing(), "too few to tell");
        t.evicted(300);
        assert!(!t.thrashing());
        t.refaulted(101);
        assert!(t.thrashing());
        // Old trouble fades once evictions stick.
        t.evicted(8 * Thrash::WINDOW);
        assert!(!t.thrashing() && t.evicted < Thrash::WINDOW);
    }

    #[test]
    fn a_refault_counts_once() {
        let mut g = Ghosts::<1024>::new();
        assert!(!g.read_in(7, 3));
        g.evicted(7, 3);
        assert!(!g.read_in(8, 3) && !g.read_in(7, 4));
        assert!(g.read_in(7, 3));
        assert!(!g.read_in(7, 3));
    }
}
