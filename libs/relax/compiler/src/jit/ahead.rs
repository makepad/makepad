//! Run-ahead O3 (`--ahead`), the compile-ahead policy and speculative builds.

use super::*;

// ------------------------------------------------------------ run-ahead O3 (`--ahead`)
//
// Mode 2 (`makepad run --ahead`, RELAX_AHEAD_O3=1): once startup has settled, spare cores get
// ready what the program can reach but has not called. Each such slot gets two things, and its
// tiering state stays that of a slot nobody has called:
//  - its first code, built as a speculative worker's and left for the first call to install,
//    which also records it in the cache;
//  - a stand-in: an O3 build of the slot that its first lazy call runs once, in place of that
//    first code (ahead_o3_first_call).
// A stand-in is never the slot's code. It has no cache entry, registers nothing that builds a slot
// again, and no later call enters it: counting, the counted build, the profiled O3 build and the
// cache entries are those of a run without the mode. (A stand-in installed as the slot's O3 code
// made callers be built again from their counts that such a run never builds: they inlined hot
// callees with counts of their own, which then ran 1.3-2.4x slower; and its unprofiled code
// reached the disk cache.)
// A slot whose code the disk cache holds is linked ahead and left for its first call too, with
// what a link does to the tiering (cached_tier1, the O2 mark) held back until that call: done
// ahead, linked O3 code counted as proof that a slot nobody called was hot (LinkedAhead).
// Several threads do this while the rest of the process is idle. Before every item each looks for
// foreground work (a lazy compile, a live patch, a queued tier-up, processor time taken outside
// these threads) and for the memory it may still take.

/// Foreground compiles must be this long past before the next item starts.
pub(super) const AHEAD_O3_IDLE_NS: u64 = 150_000_000;

/// Slots one publish looks at for candidates.
pub(super) const AHEAD_O3_SCAN: usize = 2048;

/// How long a thread with nothing to take waits for the others' items to add to the queues.
pub(super) const AHEAD_O3_WAIT: std::time::Duration = std::time::Duration::from_millis(5);

/// A function with no loop and fewer RIR instructions waits behind the ones that compute.
pub(super) const AHEAD_O3_BIG_INSTS: usize = 24;

/// A function of `core`, `alloc` or `std` with no loop and fewer RIR instructions gets no
/// stand-in of its own: O3 callers inline it, and one that is called on its own and turns hot is
/// still promoted from its counts.
pub(super) const AHEAD_O3_STD_MIN_INSTS: usize = 32;

/// Candidates one thread takes under one `AHEAD_O3` lock and looks at in one publish.
pub(super) const AHEAD_STEP_BATCH: usize = 32;

/// How long one batch's publish links stored code before it hands the rest back: a program
/// request that comes meanwhile waits no longer than this plus one link.
pub(super) const AHEAD_LINK_BUDGET_NS: u64 = 500_000;

/// Finished stand-ins one publish keeps (ahead_o3_keep_batch).
pub(super) const AHEAD_INSTALL_BATCH: usize = 8;

/// A finished stand-in waits no longer than this for others to be kept with.
pub(super) const AHEAD_INSTALL_MAX_AGE_NS: u64 = 25_000_000;

/// The resident set is read from the system once per this long, for all the threads.
pub(super) const AHEAD_RSS_SAMPLE_NS: u64 = 50_000_000;

/// Idle looks in a row before the foreground counts as idle again. One busy look says busy at once.
pub(super) const AHEAD_LOAD_IDLE_HYSTERESIS: u8 = 2;

/// A finished stand-in, as its build left it off the owner: kept with others in one publish
/// (ahead_o3_keep_batch), which checks it against the slot as it is by then.
pub(super) struct PendingStandin {
    pub(super) id: u32,
    /// the slot's version and the patch epoch its build took
    pub(super) version: u32,
    pub(super) epoch: u64,
    /// the machine code with its unwind trailer (the cache record is made from the whole of it)
    pub(super) code: Vec<u8>,
    pub(super) map: Vec<(u32, u64)>,
    pub(super) relocs: Vec<relax_backend::rir::RelocAt>,
    pub(super) inlined: Vec<u32>,
    pub(super) nounwind_used: Vec<(u32, bool)>,
    pub(super) frame_size: u32,
    pub(super) self_call: bool,
    pub(super) digest: std::sync::Arc<crate::gate::CodeDigest>,
    /// the bodies behind the callee summaries the build read (`collect_ip_summaries`)
    pub(super) ip_summary_deps: Vec<u32>,
    /// the build's owner and off-owner processor time (Stats::tier1_locked_ns, tier1_free_ns)
    pub(super) owner_ns: u64,
    pub(super) free_ns: u64,
    /// wall ns when it was queued
    pub(super) enqueued_ns: u64,
}

/// What one batch's publish found (ahead_o3_step_and_link_batch).
#[derive(Default)]
pub(super) struct BatchStepResult {
    /// what the thread does off the owner, with the queue each came from: a slot's first code
    /// (`Compile`; `Cached` where its stored entry is built, not linked), its stand-in (`Build`)
    pub(super) work: Vec<(u32, usize, AheadStep)>,
    /// not now (`Later`), and the small fns that move to the last queue (`DeferSmall`)
    pub(super) later: Vec<(u32, usize)>,
    pub(super) defer_small: Vec<u32>,
    /// what the publish did not look at: a program request waited, or the link budget ran out
    pub(super) unprocessed: Vec<(u32, usize)>,
    /// slots whose stored code this publish linked
    pub(super) linked_cached: u32,
}

pub(super) const AO_QUEUED: usize = 0;

pub(super) const AO_COMPILED: usize = 1;

pub(super) const AO_CACHED: usize = 2;

pub(super) const AO_PAUSED_RAM: usize = 3;

pub(super) const AO_YIELDS: usize = 4;

pub(super) const AO_USED: usize = 5;

/// The driver's switch (`--ahead`, RELAX_AHEAD_O3: RuntimeOptions::ahead_o3), before main.
pub fn set_ahead_o3(on: bool) {
    AHEAD_O3_ON.store(on, Ordering::Relaxed);
}

/// (queued, compiled, cached, paused_ram, yields, used) of this run's run-ahead O3.
pub fn ahead_o3_stats() -> [u64; 6] {
    std::array::from_fn(|k| AHEAD_O3_STATS[k].load(Ordering::Relaxed))
}

/// Whether run-ahead O3 has had anything to do in this process (false, one load: the mode is off).
pub(super) fn ahead_o3_found_work() -> bool {
    AHEAD_O3_STATS[AO_QUEUED].load(Ordering::Relaxed) != 0
}

/// Whether run-ahead O3 is building the first code of slot `id`.
pub(super) fn ahead_o3_builds_first_code(up: *mut Unit, id: u32) -> bool {
    ahead_o3_found_work() && AHEAD_O3.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|a| a.unit == up as usize && a.first_code.contains(&id))
}

/// The counters as `inspect` and the O3 statistics print them (None: the mode is off).
pub fn ahead_o3_line() -> Option<String> {
    AHEAD_O3_ON.load(Ordering::Relaxed).then(|| {
        let s = ahead_o3_stats();
        format!("ahead_o3_queued={} ahead_o3_compiled={} ahead_o3_cached={} ahead_o3_paused_ram={} ahead_o3_yields={} ahead_o3_used={}", s[0], s[1], s[2], s[3], s[4], s[5])
    })
}

/// Minimum interval between pressure-triggered memo/settle reclamations when `ahead_o3_ram_full` trips.
pub(super) const AHEAD_O3_RECLAIM_NS: u64 = 3_000_000_000;

/// What run-ahead O3 has found and done in one unit.
#[derive(Default)]
pub(super) struct AheadO3 {
    pub(super) unit: usize,
    /// candidates, most urgent first: [0] callees one or two calls from code that ran, [1] the
    /// application's other reachable fns (a loop or AHEAD_O3_BIG_INSTS), [2] its small ones
    pub(super) queues: [std::collections::VecDeque<u32>; 3],
    pub(super) seen: std::collections::HashSet<u32>,
    /// slots offered only through cached optimised (O2/O3/stand-in) callers whose relocs reflect
    /// inlined bodies: pre-link if cached on disk, skip fresh compilation unless a non-optimised
    /// caller also reaches them (prevents multi-hop inlining cascade across warm launches)
    pub(super) cached_only: std::collections::HashSet<u32>,
    /// slots currently popped and being built by run-ahead O3 threads
    pub(super) working: std::collections::HashSet<u32>,
    /// slots whose first code its threads are building
    pub(super) first_code: std::collections::HashSet<u32>,
    /// stand-ins no call has taken yet: the code, and the patch epoch it was built in
    pub(super) standins: HashMap<u32, (u64, u64)>,
    /// candidates that could not be taken yet, with their queue: queued again after a wait
    pub(super) later: Vec<(u32, usize)>,
    /// the next slot the scan looks at
    pub(super) scan: usize,
    /// the resident set when it began (ratchets downward after settles)
    pub(super) rss_base: u64,
    /// the resident set after the most recent settle (re-anchors after each settle completes)
    pub(super) settled_rss: u64,
    /// last observed `crate::run::settle_completed()` sequence number
    pub(super) last_settle_seq: u64,
    /// wall_ns of the last RAM-pressure reclamation trigger
    pub(super) last_reclaim_ns: u64,
    /// `AO_COMPILED + AO_CACHED` at the last idle reclamation trigger
    pub(super) idle_settled: u64,
    /// `(ahead_done, demand_and_tier_done, borrowck_checked, patch_epoch)` at the last `later` retry
    pub(super) later_state: Option<(u64, u64, u64, u64)>,
    /// its thread runs
    pub(super) started: bool,
    /// stand-ins built, linked and used at the last report of them
    pub(super) reported: u64,
    /// finished stand-ins that wait for their publish (ahead_o3_enqueue_standin)
    pub(super) pending_installs: Vec<PendingStandin>,
    /// (tests) queued stand-ins stay queued until a flush is asked for
    #[cfg(test)]
    pub(super) hold_installs: bool,
}

impl AheadO3 {
    fn has_standin(&self, id: u32) -> bool {
        self.standins.contains_key(&id) || self.pending_installs.iter().any(|p| p.id == id)
    }

    fn installs_due(&self, now: u64) -> bool {
        self.pending_installs.len() >= AHEAD_INSTALL_BATCH || self.pending_installs.first().is_some_and(|p| now.saturating_sub(p.enqueued_ns) >= AHEAD_INSTALL_MAX_AGE_NS)
    }
}

/// Slots currently queued or actively being compiled by run-ahead O3 for `up`, so `SettleSweep`
/// keeps their RIR (and transitive `rir_refs`) pinned until their batch completes.
pub(super) fn ahead_o3_pinned_slots(up: *mut Unit) -> Vec<u32> {
    if !ahead_o3_found_work() {
        return Vec::new();
    }
    let g = AHEAD_O3.lock().unwrap_or_else(|e| e.into_inner());
    let Some(a) = g.as_ref().filter(|a| a.unit == up as usize) else {
        return Vec::new();
    };
    let cap = a.working.len() + a.first_code.len() + a.queues.iter().map(|q| q.len()).sum::<usize>();
    let mut out = Vec::with_capacity(cap);
    out.extend(a.working.iter().copied());
    out.extend(a.first_code.iter().copied());
    for q in &a.queues {
        out.extend(q.iter().copied());
    }
    out
}

pub(super) fn with_ahead_o3<R>(up: *mut Unit, f: impl FnOnce(&mut AheadO3) -> R) -> R {
    crate::zone_alloc::kept_with(|| {
        let mut g = AHEAD_O3.lock().unwrap_or_else(|e| e.into_inner());
        let a = match &mut *g {
            Some(a) if a.unit == up as usize => a,
            g => g.insert(AheadO3 { unit: up as usize, rss_base: crate::memstat::resident(), ..AheadO3::default() }),
        };
        f(a)
    })
}

/// Run-ahead O3's threads: half the cores, two to six (RELAX_AHEAD_THREADS: `asked`, 0 unset).
pub(super) fn ahead_o3_width(cores: usize, asked: usize) -> usize {
    if asked != 0 { asked } else { (cores / 2).clamp(2, 6) }
}

/// Whether foreground work wants the machine: a run's startup (until its first present, or the
/// quiet a program that presents none settles into: startup_main), a lazy compile (now or just now), a live
/// patch, a tier-up queued or building (`mine`: the builds of run-ahead O3 among the active ones).
pub(super) fn ahead_o3_busy(mine: usize) -> bool {
    startup_phase() && !past_startup() || DEMAND_COMPILES.load(Ordering::SeqCst) != 0
        || wall_ns().saturating_sub(DEMAND_LAST.load(Ordering::SeqCst)) < AHEAD_O3_IDLE_NS
        || PATCH_OPEN.load(Ordering::SeqCst) || RELOADING.load(Ordering::SeqCst) != 0
        || queue::counts()[2] != 0 || TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).len() > mine
}

/// [`ahead_o3_busy`] for `ahead_o3_thread`, without a lock: the tier-ups being built that are not
/// run-ahead O3's own are the unit's count of them (`Unit::tier_regular_active`), so another
/// thread's stand-in build, in `TIER_ACTIVE` as every build is, never makes this one give way.
pub(super) unsafe fn ahead_o3_busy_now(up: *mut Unit) -> bool {
    startup_phase() && !past_startup() || DEMAND_COMPILES.load(Ordering::SeqCst) != 0
        || wall_ns().saturating_sub(DEMAND_LAST.load(Ordering::SeqCst)) < AHEAD_O3_IDLE_NS
        || PATCH_OPEN.load(Ordering::SeqCst) || RELOADING.load(Ordering::SeqCst) != 0
        || queue::counts()[2] != 0
        || (&*up).tier_regular_active.load(Ordering::Acquire) != 0
}

/// How long a look at the process's CPU time spans at least.
pub(super) const AHEAD_O3_LOAD_NS: u64 = 20_000_000;

/// Thread names owned by Relax's own compiler/runtime background machinery (not foreground app
/// UI/render/worker threads): matches `inspect::instrument::runtime_name` plus check/restart helpers.
pub(super) fn is_runtime_thread_name(name: &str) -> bool {
    name.starts_with("run-")
        || name.starts_with("gandalf")
        || name.starts_with("makepad-remote")
        || name == "test-deps-check"
        || name == "resume-restart"
}

/// Per-thread classification and last observed CPU time (ns) for [`AheadLoad`].
#[derive(Clone, Copy)]
pub(super) struct SeenThread {
    pub(super) id: u64,
    pub(super) program: bool,
    pub(super) looks: u8,
    pub(super) cpu: u64,
}

/// Whether the rest of the process (foreground application threads, excluding Relax's own runtime
/// and background compiler threads) is using the processor over the last span of at least
/// AHEAD_O3_LOAD_NS. Builds beside a program that computes slowed it (a benchmark's steady frames
/// by a seventh, on a 16-core box), so every thread waits for it to idle.
pub(super) struct AheadLoad {
    /// wall, process CPU and own CPU time where the span began
    pub(super) from: (u64, u64, u64),
    pub(super) busy: bool,
    /// monotonically accumulated CPU (ns) of non-runtime (program) threads across live samples
    pub(super) program_cpu: u64,
    /// threads seen at the last sample, sorted by OS thread id
    pub(super) seen: Vec<SeenThread>,
    pub(super) seeded: bool,
    /// idle looks in a row (AHEAD_LOAD_IDLE_HYSTERESIS)
    pub(super) idle_streak: u8,
    /// run-ahead O3's thread ids as last copied (ahead_o3_foreground_busy copies them again only
    /// when a thread registered since)
    pub(super) cached_tids: Vec<u64>,
    /// how many of them the last sample knew: a thread that registers later is looked at again,
    /// whatever it was taken for before
    pub(super) cached_tids_len: usize,
}

impl AheadLoad {
    /// Nothing is known before a first span has passed.
    pub(super) fn new(wall: u64, process: u64, own: u64) -> Self {
        AheadLoad { from: (wall, process, own), busy: true, program_cpu: 0, seen: Vec::new(), seeded: false, idle_streak: 0, cached_tids: Vec::new(), cached_tids_len: 0 }
    }

    /// Busy: over three fifths of one core's time went elsewhere. One such span says busy at
    /// once; idle again takes AHEAD_LOAD_IDLE_HYSTERESIS idle spans in a row (an app's frames
    /// leave idle spans between them: builds started in each one ran beside the next frame).
    pub(super) fn sample(&mut self, wall: u64, process: u64, own: u64) -> bool {
        let span = wall.saturating_sub(self.from.0);
        if span >= AHEAD_O3_LOAD_NS {
            let others = process.saturating_sub(self.from.1).saturating_sub(own.saturating_sub(self.from.2));
            if others > span / 5 * 3 {
                self.idle_streak = 0;
                self.busy = true;
            } else {
                self.idle_streak = self.idle_streak.saturating_add(1);
                if self.idle_streak >= AHEAD_LOAD_IDLE_HYSTERESIS {
                    self.busy = false;
                }
            }
            self.from = (wall, process, own);
        }
        self.busy
    }

    /// Updates program-thread CPU directly from an iterator of `(os_id, name_fn, cpu_fn)` without
    /// touching busy compiler/runtime threads' clocks (eliminating cross-core skew between
    /// `clock_gettime(CLOCK_PROCESS_CPUTIME_ID)` and per-thread clocks, and excluding `run-*` /
    /// `gandalf*` background threads like `run-settle-spill`, `run-cache-write`, `run-jit-*`,
    /// `run-app-check`, and `run-solver-free`).
    pub(super) fn sample_threads_with(
        &mut self,
        wall: u64,
        owner_tid: u64,
        ahead_tids: &[u64],
        visit: impl FnOnce(&mut dyn FnMut(u64, &dyn Fn() -> String, &dyn Fn() -> Option<u64>)),
    ) -> bool {
        let pid = std::process::id() as u64;
        let last = &self.seen;
        let mut next = Vec::with_capacity(last.len().max(16));
        let mut delta = 0u64;
        let seeded = self.seeded;
        // (a thread of run-ahead O3 registered since the last sample: one taken for the program's
        // before it did is classified again)
        let recheck = ahead_tids.len() != self.cached_tids_len;
        visit(&mut |id, name, cpu| {
            let was = last.binary_search_by_key(&id, |s| s.id).ok().map(|i| last[i]);
            let (program, looks) = match was {
                Some(s) if s.looks >= 2 && !(recheck && s.program && ahead_tids.contains(&id)) => (s.program, s.looks),
                _ => {
                    // Main thread on Linux has os_id == pid; never classify it as runtime.
                    let is_runtime = id != pid
                        && (id == owner_tid
                            || ahead_tids.contains(&id)
                            || is_runtime_thread_name(&name()));
                    (!is_runtime, was.map_or(1, |s| s.looks + 1))
                }
            };
            let prev_cpu = was.map_or(0, |s| s.cpu);
            let now_cpu = if program { cpu().unwrap_or(prev_cpu) } else { 0 };
            if seeded && program {
                delta = delta.saturating_add(now_cpu.saturating_sub(prev_cpu));
            }
            next.push(SeenThread { id, program, looks, cpu: now_cpu });
        });
        next.sort_unstable_by_key(|s| s.id);
        self.seen = next;
        self.cached_tids_len = ahead_tids.len();
        if !seeded {
            self.seeded = true;
            self.from = (wall, 0, 0);
            self.program_cpu = 0;
            self.busy = true;
            return true;
        }
        self.program_cpu = self.program_cpu.saturating_add(delta);
        self.sample(wall, self.program_cpu, 0)
    }

    /// Samples a concrete snapshot of `(os_id, thread_name, cpu_ns)` (unit tests).
    #[cfg(test)]
    pub(super) fn sample_thread_list(&mut self, wall: u64, threads: &[(u64, &str, u64)], owner_tid: u64, ahead_tids: &[u64]) -> bool {
        self.sample_threads_with(wall, owner_tid, ahead_tids, |f| {
            for &(id, name, cpu) in threads {
                f(id, &|| name.to_string(), &|| Some(cpu));
            }
        })
    }
}

/// Samples the shared monitor once a span has passed (one thread at a time; the others take what
/// it last said). Between spans it is two loads: the unit's time of the last look
/// (`Unit::ahead_fg_checked_ns`) and the answer.
pub(super) unsafe fn ahead_o3_foreground_busy(up: *mut Unit) -> bool {
    let checked = &(&*up).ahead_fg_checked_ns;
    let wall = wall_ns();
    let last = checked.load(Ordering::Relaxed);
    if wall.saturating_sub(last) >= AHEAD_O3_LOAD_NS && checked.compare_exchange(last, wall, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        if let Ok(mut g) = AHEAD_O3_LOAD.try_lock() {
            crate::zone_alloc::kept_with(|| {
                let owner_tid = owner::owner_tid();
                let load = g.get_or_insert_with(|| AheadLoad::new(wall, 0, 0));
                // (the ids only grow: copied again when a thread registered)
                let mut tids = std::mem::take(&mut load.cached_tids);
                {
                    let all = AHEAD_O3_TIDS.lock().unwrap_or_else(|e| e.into_inner());
                    if all.len() != tids.len() {
                        tids.clone_from(&all);
                    }
                }
                let busy = load.sample_threads_with(wall, owner_tid, &tids, |f| {
                    crate::inspect::threads::each_thread(|id, name, cpu| f(id, name, cpu));
                });
                load.cached_tids = tids;
                AHEAD_O3_FG_BUSY.store(busy, Ordering::Relaxed);
            });
        }
    }
    AHEAD_O3_FG_BUSY.load(Ordering::Relaxed)
}

/// The resident set, read from the system at most once per AHEAD_RSS_SAMPLE_NS for all of
/// run-ahead O3's threads (`force`: now, after a reclaim). 0: unknown.
pub(super) unsafe fn ahead_o3_resident(up: *mut Unit, force: bool) -> u64 {
    let u = &*up;
    let now = wall_ns();
    let last = u.ahead_rss_ns.load(Ordering::Relaxed);
    let cached = u.ahead_rss_cached.load(Ordering::Relaxed);
    if !force && cached != 0 && (now.saturating_sub(last) < AHEAD_RSS_SAMPLE_NS || u.ahead_rss_ns.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err()) {
        return cached;
    }
    let rss = crate::memstat::resident();
    u.ahead_rss_cached.store(rss, Ordering::Relaxed);
    u.ahead_rss_ns.store(now, Ordering::Relaxed);
    rss
}

/// Whether the resident set has grown by what a machine of `ram` bytes allows between settles
/// (compile_settle_growth, the whole-program compile's own bound).
pub(super) fn ahead_o3_ram_full(base: u64, now: u64, ram: u64) -> bool {
    now.saturating_sub(base) > compile_settle_growth(ram)
}

/// Hard RAM ceiling for run-ahead O3: pause background speculative builds only if, even after
/// periodic settles and memo eviction, resident memory grew past the machine's hard headroom
/// `(ram / 6).clamp(1536 MB, 4096 MB)` above `base` or exceeded half of physical RAM.
pub(super) fn ahead_o3_hard_ram_full(base: u64, now: u64, ram: u64) -> bool {
    let hard_growth = (ram / 6).clamp(1536 << 20, 4096 << 20);
    let over_growth = now.saturating_sub(base) > hard_growth;
    let over_total = ram > 0 && now > ram / 2;
    over_growth || over_total
}

impl Unit {
    /// Whether run-ahead O3 leaves `id` out for what it is: no body of its own to build, or code
    /// that runs when something has gone wrong or is being printed.
    pub(super) fn ahead_o3_never(&self, id: u32) -> bool {
        let f = &self.fns[id as usize];
        let body = match &f.key {
            FnKey::Inst(d, _) => matches!(self.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn),
            FnKey::Closure(file, _, parent) => self.has_body(*parent, *file),
            FnKey::Shim(_) | FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => false,
        };
        let name: &str = &f.name;
        !body || f.build_err.is_some() || name.contains("core::panicking") || name.contains("Debug>::fmt") || name.contains("Display>::fmt")
            || name.contains("core::fmt::") || name.contains("raw_vec::handle_error") || is_cold_fn(self, id)
    }

    /// Whether slot `id` is an instance of a fn of `core`, `alloc` or `std` (a closure: its fn's).
    pub(super) fn ahead_o3_is_std(&self, id: u32) -> bool {
        let d = match &self.fns[id as usize].key {
            FnKey::Inst(d, _) => *d,
            FnKey::Closure(_, _, parent) => return *parent != id && self.ahead_o3_is_std(*parent),
            _ => return false,
        };
        matches!(self.prog.syms.str(self.prog.crates[self.prog.def(d).krate as usize].name), "core" | "alloc" | "std")
    }

    /// Whether slot `id` is the application's own (not std, not a dependency's).
    pub(super) fn ahead_o3_app(&self, id: u32) -> bool {
        let d = match &self.fns[id as usize].key {
            FnKey::Inst(d, _) => *d,
            FnKey::Closure(_, _, parent) => return *parent != id && self.ahead_o3_app(*parent),
            _ => return false,
        };
        let krate = self.prog.def(d).krate;
        krate == crate::layout::root_crate() || crate::borrowck::event::app_crate(&self.prog, krate)
    }

    /// Whether `calls(id)` comes from optimised (O2/O3/stand-in O3) code of a slot that was
    /// linked from the disk cache / startup image rather than freshly compiled/edited O1/baseline
    /// RIR. Optimised bodies have already inlined their direct callees and therefore expose deeper
    /// cold slow-path callees (`core::`/dep fallbacks) that were not part of the uninlined call
    /// graph; scanning them pre-links already-cached callees without triggering a multi-hop
    /// recompilation cascade across warm launches (including when a prelinked slot is upgraded
    /// to O2/O3 in the background during this run and gets `RIR_TIER_UP` in `f.rir_refs`).
    pub(super) fn ahead_o3_inlined_cached(&self, id: u32) -> bool {
        let Some(c) = self.cache.as_ref() else { return false };
        if !c.warm_code_boot {
            return false;
        }
        let f = &self.fns[id as usize];
        if f.patch_gen != 0 {
            return false;
        }
        // When this cache already holds a completed `--ahead` pass for this program, every
        // unedited slot linked from the cache/startup image already had its `--ahead` graph
        // built and persisted: pre-link its cached callees without recompiling deeper
        // inlining-exposed cold paths across warm launches. Edited/new slots miss `c.is_linked`
        // and expand normally, and stale stand-ins whose inlined callees changed fail
        // `cert_valid` during `AheadStep::Cached` and recompile cleanly.
        if c.warm_ahead_boot && c.is_linked(id) {
            return true;
        }
        if !f.rir_refs.is_empty() {
            return c.is_linked(id) && (f.rir_from == RIR_TIER_UP || f.o3.load(Ordering::Relaxed) || f.cached_o2.load(Ordering::Relaxed));
        }
        if f.compiled {
            return f.o3.load(Ordering::Relaxed) || f.cached_o2.load(Ordering::Relaxed);
        }
        f.spec.as_ref().and_then(|s| s.deferred.as_deref()).is_some_and(|d| d.o2 || d.tier1.is_some())
    }

    /// Looks at the next AHEAD_O3_SCAN slots (a publish): the callees one and two calls from code
    /// that ran, and the application's fns anything built so far calls.
    pub(super) fn ahead_o3_scan(&self, a: &mut AheadO3) -> bool {
        let n = self.fns.len();
        if a.scan >= n {
            a.scan = 0;
        }
        let end = (a.scan + AHEAD_O3_SCAN).min(n);
        let code = self.code.read().unwrap_or_else(|e| e.into_inner());
        // what a slot calls: its RIR's references, else (code linked from the disk cache has no
        // RIR) its code's, installed or waiting for its first call
        let calls = |s: u32| -> std::borrow::Cow<[u32]> {
            let f = &self.fns[s as usize];
            if !f.rir_refs.is_empty() {
                return (&f.rir_refs[..]).into();
            }
            if f.compiled {
                return code.refs_at(f.code).map_or(&[][..], |r| r.slots()).into();
            }
            let targets = f.spec.iter().flat_map(|s| &s.relocs).filter_map(|r| match r.target {
                relax_backend::rir::Reloc::Call(c) | relax_backend::rir::Reloc::Body(c) => Some(c),
                _ => None,
            });
            targets.collect::<Vec<_>>().into()
        };
        // (a warm boot: the disk cache may hold code for what std's fns call)
        let warm = self.cache.as_ref().is_some_and(|c| c.warm_code_boot);
        for s in a.scan as u32..end as u32 {
            let f = &self.fns[s as usize];
            let ran = f.compiled || f.ran_before.load(Ordering::Relaxed);
            // (code linked ahead: what it calls ran in the run that stored it, std too;
            // cached `--ahead` stand-in O3 entries were compiled speculatively without running,
            // so expand only their app callees to match cold `--ahead`'s candidate graph)
            let linked = f.spec.as_ref().is_some_and(|s| s.deferred.is_some())
                && !self.cache.as_ref().is_some_and(|c| c.standin_o3_linked.contains(&s));
            let s_inlined = self.ahead_o3_inlined_cached(s);
            for &c in calls(s).iter() {
                if ran {
                    self.ahead_o3_offer(a, c, 0, s_inlined);
                    if (c as usize) >= self.fns.len() {
                        continue;
                    }
                    // the second call ends at std: what a fn of core, alloc or std calls is
                    // linked when the disk cache holds it and never built from here (the fan-out
                    // of std's helpers was most of what the mode built)
                    let c_std = self.ahead_o3_is_std(c);
                    if c_std && !warm {
                        continue;
                    }
                    let c_inlined = s_inlined || c_std || self.ahead_o3_inlined_cached(c);
                    for &d in calls(c).iter() {
                        self.ahead_o3_offer(a, d, 0, c_inlined);
                    }
                } else if linked || self.ahead_o3_app(c) {
                    self.ahead_o3_offer(a, c, 1, s_inlined);
                }
            }
        }
        a.scan = end;
        end < n
    }

    /// Queues `id` once, unless it has code or never gets any this way. One a speculative worker
    /// linked at O3 from the disk cache is counted: the cache has it. When `cached_only` is true,
    /// `id` is linked if already cached on disk and skipped otherwise, unless a non-optimised
    /// caller also offers it.
    pub(super) fn ahead_o3_offer(&self, a: &mut AheadO3, id: u32, queue: usize, cached_only: bool) {
        if id as usize >= self.fns.len() {
            return;
        }
        let f = &self.fns[id as usize];
        if f.compiled || self.ahead_o3_never(id) {
            return;
        }
        if f.o3.load(Ordering::Relaxed) {
            if f.spec.is_some() && a.seen.insert(id) {
                AHEAD_O3_STATS[AO_CACHED].fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        if !a.seen.insert(id) {
            if !cached_only && a.cached_only.remove(&id) && f.spec.is_none() && !a.has_standin(id) {
                a.queues[queue].push_back(id);
            }
            return;
        }
        if cached_only {
            a.cached_only.insert(id);
        }
        a.queues[queue].push_back(id);
        AHEAD_O3_STATS[AO_QUEUED].fetch_add(1, Ordering::Relaxed);
    }
}

/// What a candidate needs now.
#[derive(Debug, PartialEq)]
pub(super) enum AheadStep {
    /// nothing: it has code (it ran, or the tiering owns it), a stand-in, or never gets one here
    Skip,
    /// the code the disk cache holds, linked and left for its first call (Deferred)
    Cached,
    /// not now: its verdict is pending, a build of it is in flight, the code window is lean
    Later,
    /// its first code, for the first call to install
    Compile,
    /// small non-looping fn in queue 1: defer to queue 2 behind larger / looping fns
    DeferSmall,
    /// its stand-in
    Build,
}

/// Slot `id`'s step (a publish; the tests' one candidate at a time).
#[cfg(test)]
pub(super) unsafe fn ahead_o3_step(up: *mut Unit, id: u32, queue: usize) -> AheadStep {
    let (cached_only, standin) = with_ahead_o3(up, |a| (a.cached_only.contains(&id), a.has_standin(id)));
    ahead_o3_step_known(up, id, queue, cached_only, standin)
}

/// `ahead_o3_step` with what `AheadO3` says of the slot already read (a batch reads it for all
/// its slots under one lock): `cached_only`, and whether a stand-in of it waits.
pub(super) unsafe fn ahead_o3_step_known(up: *mut Unit, id: u32, queue: usize, cached_only: bool, standin: bool) -> AheadStep {
    let u = &*up;
    let f = &u.fns[id as usize];
    if u.tier1.is_none() || f.compiled || f.o3.load(Ordering::Relaxed) || u.ahead_o3_never(id) || u.forward_of(id).is_some() {
        return AheadStep::Skip;
    }
    if f.building || f.inflight.load(Ordering::Acquire) || u.lean_now() || f.unverified.load(Ordering::Relaxed) {
        return AheadStep::Later;
    }
    if f.patch_gen != 0 || !u.o3_allowed(id) || crate::inspect::instrument::active(id) || with_rt(|rt| rt.out.contains_key(&id)) {
        return AheadStep::Skip;
    }
    if f.spec.is_none() {
        if (&mut *up).has_stored_entry(id) {
            return AheadStep::Cached;
        }
        return if cached_only { AheadStep::Skip } else { AheadStep::Compile };
    }
    // (code a speculative worker linked from the cache has no stand-in: the cache's is the run's)
    if f.spec.as_ref().is_some_and(|s| !s.record) {
        return AheadStep::Skip;
    }
    if standin {
        return AheadStep::Skip;
    }
    if u.ahead_o3_is_std(id) && f.rir.as_ref().is_some_and(|r| !ahead_o3_loops(r) && relax_codegen::opt::inst_count(r) < AHEAD_O3_STD_MIN_INSTS) {
        return AheadStep::Skip;
    }
    if queue == 1 && f.rir.as_ref().is_some_and(|r| !ahead_o3_computes(r)) {
        return AheadStep::DeferSmall;
    }
    AheadStep::Build
}

pub(super) fn ahead_o3_loops(rir: &relax_backend::rir::Func) -> bool {
    let reach = relax_backend::regalloc::reachable(rir);
    relax_backend::regalloc::loop_depths(rir, &reach).iter().any(|&d| d != 0)
}

/// Whether `rir` has a loop or enough instructions to be worth building before the small fns.
pub(super) fn ahead_o3_computes(rir: &relax_backend::rir::Func) -> bool {
    relax_codegen::opt::inst_count(rir) >= AHEAD_O3_BIG_INSTS || ahead_o3_loops(rir)
}

/// One batch's steps in one publish (inside `publish_or_bail`): every slot's step, and the slots
/// whose code the disk cache holds linked here and left for their first calls, where each took a
/// publish for its step and its build's publishes for the link.
pub(super) unsafe fn ahead_o3_step_and_link_batch(up: *mut Unit, batch: &[(u32, usize)]) -> BatchStepResult {
    ahead_o3_step_and_link_batch_with(up, batch, AHEAD_LINK_BUDGET_NS, wall_ns, owner::program_waiting)
}

/// `ahead_o3_step_and_link_batch` with its link budget, its clock and the program's wait given
/// (tests say them). It stops before a slot, never before the first, once `waiting()` or once a
/// link was made and `link_budget_ns` passed: the rest comes back in `unprocessed`.
pub(super) unsafe fn ahead_o3_step_and_link_batch_with(up: *mut Unit, batch: &[(u32, usize)], link_budget_ns: u64, clock: impl Fn() -> u64, waiting: impl Fn() -> bool) -> BatchStepResult {
    let mut out = BatchStepResult::default();
    // what AheadO3 says of the slots, under one lock
    let mut known: Vec<(bool, bool)> = Vec::with_capacity(batch.len());
    with_ahead_o3(up, |a| known.extend(batch.iter().map(|&(id, _)| (a.cached_only.contains(&id), a.has_standin(id)))));
    let t0 = clock();
    for (i, &(id, queue)) in batch.iter().enumerate() {
        if i > 0 && (waiting() || out.linked_cached > 0 && clock().saturating_sub(t0) >= link_budget_ns) {
            out.unprocessed.extend_from_slice(&batch[i..]);
            break;
        }
        let (cached_only, standin) = known[i];
        match ahead_o3_step_known(up, id, queue, cached_only, standin) {
            AheadStep::Skip => {}
            AheadStep::Later => out.later.push((id, queue)),
            AheadStep::DeferSmall => out.defer_small.push(id),
            step @ (AheadStep::Compile | AheadStep::Build) => out.work.push((id, queue, step)),
            AheadStep::Cached => {
                // (what an earlier slot's link noted is not this one's)
                let _ = owner::take_needs();
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| link_cached_ahead_on_owner(up, id))) {
                    Ok(LinkCached::Linked) => out.linked_cached += 1,
                    Ok(LinkCached::AlreadyDone) => {}
                    // its build links and verifies it
                    Ok(LinkCached::Verify) => out.work.push((id, queue, AheadStep::Cached)),
                    // an entry that no longer links: built as a slot without one is
                    Ok(LinkCached::Missed) => {
                        if !cached_only {
                            out.work.push((id, queue, AheadStep::Compile));
                        }
                    }
                    Err(p) => match p.downcast::<crate::preempt::PublishBail>() {
                        Ok(b) => {
                            let _ = owner::take_needs();
                            if !b.slots.is_empty() {
                                // the link needs fronts made off the owner: its build makes them
                                // and takes again (take_prefronted)
                                out.work.push((id, queue, AheadStep::Cached));
                            } else {
                                // what no front helps (an initializer, JIT code, a wait): a build
                                // would bail on it again. The slot is left to its first call.
                                owner::BAILS[owner::BAIL_DROPPED].fetch_add(1, Ordering::Relaxed);
                                let td = match b.what { "front" => TD_NO_SLOT, "initializer" | "promoted initializer" => TD_INITIALIZER, "jit" => TD_JIT, _ => TD_WAIT };
                                SPEC_TAKE_DROPS[td as usize].fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(p) => std::panic::resume_unwind(p),
                    },
                }
            }
        }
    }
    let _ = owner::take_needs();
    out
}

/// What a candidate's step left for this thread (off the owner): its first code, or its stand-in.
/// True: the slot goes back to the front of its queue, for its stand-in.
pub(super) unsafe fn ahead_o3_work(up: *mut Unit, id: u32, step: &AheadStep) -> bool {
    match step {
        AheadStep::Compile | AheadStep::Cached => {
            // (marked: split_begin and split_finish leave the code for the first call)
            with_ahead_o3(up, |a| a.first_code.insert(id));
            let built = spec_build(up, id);
            with_ahead_o3(up, |a| a.first_code.remove(&id));
            // code built here (also where a stored entry no longer links): its stand-in is the
            // queue's next item. Code from the cache needs none: it is what the run runs (and
            // skips the owner publish when `spec_build` did not run its back end).
            built && SPEC_BACK_RAN.with(|b| b.get()) && owner::publish(|| !(&*up).fns[id as usize].compiled && (&*up).fns[id as usize].spec.as_ref().is_some_and(|s| s.record))
        }
        AheadStep::Build => {
            let _standin = StandinBuild::on();
            let _active = Counted::on(&AHEAD_O3_ACTIVE);
            // (a finished one is queued for its publish: ahead_o3_enqueue_standin)
            compile_tier1(up, id);
            false
        }
        AheadStep::Skip | AheadStep::Later | AheadStep::DeferSmall => false,
    }
}

/// One candidate of queue `queue`, taken a step here (off the owner): its first code, or its
/// stand-in, kept before this returns. A small fn of the second queue moves to the third once its
/// body says so. (The tests' drain; the threads take a batch at a time: ahead_o3_run_batch.)
#[cfg(test)]
pub(super) unsafe fn ahead_o3_item(up: *mut Unit, id: u32, queue: usize) {
    match owner::publish(|| ahead_o3_step(up, id, queue)) {
        AheadStep::Skip => {}
        // (looked at again once the queues are empty and a wait has passed: a verdict that is
        // still coming kept these threads asking the owner for it without a pause)
        AheadStep::Later => with_ahead_o3(up, |a| a.later.push((id, queue))),
        AheadStep::DeferSmall => with_ahead_o3(up, |a| a.queues[2].push_back(id)),
        step => {
            if ahead_o3_work(up, id, &step) {
                with_ahead_o3(up, |a| a.queues[queue].push_front(id));
            }
            if step == AheadStep::Build {
                ahead_o3_flush_standins(up);
            }
        }
    }
}

/// A popped batch on this thread: its steps in one publish, then what they left for it, one
/// candidate after another, until `give_way()` (asked before each).
/// `pin` holds the batch in `AheadO3::working`. A slot leaves it under the lock that queues the
/// slot again or as its work ends, never later: a thread that pops a requeued slot pins it
/// itself, and that pin is not this batch's to take away.
pub(super) unsafe fn ahead_o3_run_batch(up: *mut Unit, batch: &[(u32, usize)], mut pin: AheadWorkingBatch, give_way: &dyn Fn() -> bool) {
    let res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| owner::publish_or_bail(|| ahead_o3_step_and_link_batch(up, batch)))) {
        Ok(Ok(res)) => res,
        // (each link's bail is caught where it is made: a bail or a panic of the publish itself
        // is not expected. No candidate is lost to one: the batch is looked at again once
        // something changed, as slots that could not be taken are.)
        _ => BatchStepResult { later: batch.to_vec(), ..BatchStepResult::default() },
    };
    with_ahead_o3(up, |a| {
        for &(id, queue) in res.unprocessed.iter().rev() {
            a.queues[queue].push_front(id);
        }
        a.later.extend(res.later.iter().copied());
        a.queues[2].extend(res.defer_small.iter().copied());
        for &(id, _) in batch {
            if !res.work.iter().any(|w| w.0 == id) {
                a.working.remove(&id);
            }
        }
        // (what is left to do, the next one last)
        pin.ids.clear();
        pin.ids.extend(res.work.iter().rev().map(|w| w.0));
    });
    for (k, (id, queue, step)) in res.work.iter().enumerate() {
        if give_way() {
            with_ahead_o3(up, |a| {
                for &(id, queue, _) in res.work[k..].iter().rev() {
                    a.working.remove(&id);
                    a.queues[queue].push_front(id);
                }
                pin.ids.clear();
            });
            break;
        }
        // a build that fails here is a slot left to the ordinary tiers
        let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ahead_o3_work(up, *id, step))).unwrap_or(false);
        with_ahead_o3(up, |a| {
            a.working.remove(id);
            pin.ids.pop();
            if again {
                a.queues[*queue].push_front(*id);
            }
        });
    }
}

/// STANDIN_BUILD for a scope.
pub(super) struct StandinBuild;

impl StandinBuild {
    pub(super) fn on() -> Self {
        STANDIN_BUILD.set(true);
        StandinBuild
    }
}

impl Drop for StandinBuild {
    fn drop(&mut self) {
        STANDIN_BUILD.set(false);
    }
}

/// Queues a finished stand-in for its publish, and asks for that publish (`ahead_o3_flush_standins`)
/// when a full or aged batch is due and the foreground and tier workers are idle, or on `force`.
/// Returns the stand-ins kept now.
pub(super) unsafe fn ahead_o3_enqueue_standin(up: *mut Unit, item: PendingStandin, force: bool) -> usize {
    let now = wall_ns();
    let due = with_ahead_o3(up, |a| {
        a.pending_installs.push(item);
        #[cfg(test)]
        if a.hold_installs && !force {
            return false;
        }
        force || a.installs_due(now)
    });
    if due && (force || (!ahead_o3_foreground_busy(up) && !ahead_o3_busy_now(up))) { ahead_o3_flush_standins(up) } else { 0 }
}

/// Whether a full batch is ready or the oldest stand-in has waited AHEAD_INSTALL_MAX_AGE_NS.
pub(super) fn ahead_o3_installs_due(up: *mut Unit) -> bool {
    let now = wall_ns();
    with_ahead_o3(up, |a| a.installs_due(now))
}

/// Keeps the queued stand-ins, AHEAD_INSTALL_BATCH a publish. Returns how many were kept. A
/// publish that gave the owner to a program request leaves the rest queued, first in line.
pub(super) unsafe fn ahead_o3_flush_standins(up: *mut Unit) -> usize {
    let mut kept = 0;
    loop {
        let items: Vec<PendingStandin> = with_ahead_o3(up, |a| {
            let n = a.pending_installs.len().min(AHEAD_INSTALL_BATCH);
            a.pending_installs.drain(..n).collect()
        });
        if items.is_empty() {
            return kept;
        }
        let (n, rest) = owner::publish(|| ahead_o3_keep_batch(up, items));
        kept += n;
        if !rest.is_empty() {
            with_ahead_o3(up, |a| { a.pending_installs.splice(0..0, rest); });
            return kept;
        }
    }
}

/// (publish) Keeps finished stand-ins for their slots' first calls, in one publish and under one
/// write lock of the code tables: see `ahead_o3_keep_batch_with`.
pub(super) unsafe fn ahead_o3_keep_batch(up: *mut Unit, items: Vec<PendingStandin>) -> (usize, Vec<PendingStandin>) {
    ahead_o3_keep_batch_with(up, items, owner::program_waiting)
}

/// `ahead_o3_keep_batch` with the program's wait given (tests say it). Each stand-in is kept if it
/// is verified code of a slot still without code and nothing was patched since its build took the
/// slot: its code is placed and indexed as an earlier body of the slot is (unwinding and stack
/// traces find it), its guards and the copies it inlined are noted as installed code's are, the
/// slot is left as it is, and the cache records it as a provisional stand-in. One that is not is
/// dropped, nothing placed. Before a stand-in, never before the first, it stops once `waiting()`:
/// those come back, the count kept (AO_COMPILED) beside them.
pub(super) unsafe fn ahead_o3_keep_batch_with(up: *mut Unit, items: Vec<PendingStandin>, waiting: impl Fn() -> bool) -> (usize, Vec<PendingStandin>) {
    struct Placed {
        item: PendingStandin,
        at: u64,
        len: usize,
        unwind: relax_backend::rir::SplitUnwindInfo,
        group: Option<crate::invalid::Group>,
    }
    let u = &mut *up;
    let installed = with_ahead_o3(up, |a| items.iter().map(|p| p.id).filter(|id| a.standins.contains_key(id)).collect::<Vec<_>>());
    let mut placed: Vec<Placed> = Vec::with_capacity(items.len());
    let mut rest = Vec::new();
    let mut first = true;
    let mut items = items.into_iter();
    while let Some(item) = items.next() {
        if !std::mem::take(&mut first) && waiting() {
            rest.push(item);
            rest.extend(items);
            break;
        }
        u.stats.tier1_locked_ns += item.owner_ns;
        u.stats.tier1_free_ns += item.free_ns;
        let id = item.id;
        if installed.contains(&id) || placed.iter().any(|p| p.item.id == id) {
            continue;
        }
        let f = &u.fns[id as usize];
        let current = !f.compiled && f.version == item.version && !f.unverified.load(Ordering::Relaxed)
            && PATCH_EPOCH.load(Ordering::SeqCst) == item.epoch && !PATCH_OPEN.load(Ordering::SeqCst) && !u.code_lean();
        if !current || relax_codegen::interp::blob::is_blob(&item.code) {
            continue;
        }
        let unwind = relax_backend::rir::split_unwind_info(&item.code);
        let len = unwind.code_len;
        if !u.link_check(&item.code[..len], &item.relocs) {
            continue;
        }
        let group = crate::invalid::group_of(u, id, 0, &item.inlined);
        if group.is_some_and(|g| crate::invalid::is_dead(u, g)) {
            continue;
        }
        note_code_guard_reads(u, &item.relocs);
        // (it runs once: not among the hot code)
        let Ok(at) = u.emit_grouped(group, &item.code[..len], &item.relocs) else { continue };
        placed.push(Placed { item, at, len, unwind, group });
    }
    if placed.is_empty() {
        return (0, rest);
    }
    let refs: Vec<CodeRefs> = placed.iter().map(|p| CodeRefs::of_relocs(u, &p.item.relocs)).collect();
    let kind = CodeKind::new(tier::O3, origin::FRESH);
    {
        // one write lock for the batch (each stand-in took it twice)
        let mut tables = u.code.write().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        u.ahead_code_write_locks.fetch_add(1, Ordering::Relaxed);
        for (p, refs) in placed.iter_mut().zip(refs) {
            let twin = matches!(u.fns[p.item.id as usize].key, FnKey::Sandbox(_));
            tables.install_body(p.at, p.len as u32, p.item.id, p.unwind.host.take(), p.unwind.part.take(),
                kind, twin, Some(&p.item.inlined), Some((Some(p.item.digest.clone()), crate::gate::DigestOrigin::O3)), Some(refs));
        }
    }
    let epoch = PATCH_EPOCH.load(Ordering::SeqCst);
    let perf = perf_map_on();
    for p in &placed {
        let (item, id, at, len) = (&p.item, p.item.id, p.at, p.len);
        u.notify_code_indexed(id, len as u32, kind);
        code_growth(GROW_TIERUP, len);
        if perf {
            perf_map(at, len, &format!("{} [O3 ahead]", u.fns[id as usize].name));
        }
        let f = &mut u.fns[id as usize];
        let (version, patch_gen) = (f.version, f.patch_gen);
        crate::zone_alloc::slots_with(|| f.history.get_or_insert_with(Default::default).retired.push((at, len as u32, PcMap::new(&item.map), patch_gen)));
        if let Some(g) = p.group {
            crate::invalid::note_install(u, g, id, at, len as u32, version);
        }
        for &c in &item.inlined {
            u.exec_event(c, "inline");
            if c != id {
                note_inlined_copy(u, c, id);
            }
        }
        if !u.aux {
            crate::harness::reach::note(id, item.inlined.iter().copied().chain(body_calls(&item.relocs)));
        }
        u.stats.code_bytes += len as u64;
        // what the stand-in took: its copies and the nounwind answers it stood on
        u.fact_deps.record_inlined(id, item.inlined.iter().copied());
        u.fact_deps.record_nounwind(id, item.nounwind_used.iter().filter(|x| x.1).map(|x| x.0));
        // ... and the bodies behind the callee summaries it read (before its cache record: the
        // certificate reads `body_deps`)
        u.fact_deps.record_ip_summary(id, item.ip_summary_deps.iter().copied());
        note_body_deps(u, id, item.ip_summary_deps.iter().copied());
        let recursive = item.self_call || item.inlined.contains(&id);
        let frame_max = if recursive { TIER1_CACHE_FRAME_MAX } else { TIER1_CACHE_FRAME_MAX_FLAT };
        if item.frame_size <= frame_max && !inspect_o3_on() {
            if let Some(c) = u.cache.take() {
                // (the record is made from the code with its unwind trailer)
                let rec = c.defer_record_o3_standin(u, id, &item.code, &item.relocs, &item.map, &item.inlined, &item.nounwind_used, item.digest.clone());
                u.cache = Some(c);
                if let Some(rec) = rec {
                    u.defer_cache_record(rec);
                }
            }
        }
    }
    with_ahead_o3(up, |a| {
        for p in &placed {
            a.standins.insert(p.item.id, (p.at, epoch));
        }
    });
    // (counted where they are kept: a stand-in dropped as stale was never one)
    AHEAD_O3_STATS[AO_COMPILED].fetch_add(placed.len() as u64, Ordering::Relaxed);
    (placed.len(), rest)
}

/// A lazy call of slot `id` is about to run `code`, the first code it just installed: its stand-in
/// instead, if one waits and no patch has come since it was built. Taken once.
pub(super) unsafe fn ahead_o3_first_call(up: *mut Unit, id: u32, code: u64) -> u64 {
    if !ahead_o3_found_work() {
        return code;
    }
    let taken = AHEAD_O3.lock().unwrap_or_else(|e| e.into_inner()).as_mut().filter(|a| a.unit == up as usize).and_then(|a| a.standins.remove(&id));
    let Some((at, epoch)) = taken else { return code };
    // (a failed compile's stub never sets first_code_ns)
    if (&*up).fns[id as usize].first_code_ns.load(Ordering::Acquire) == 0 || PATCH_EPOCH.load(Ordering::SeqCst) != epoch || PATCH_OPEN.load(Ordering::SeqCst) {
        return code;
    }
    AHEAD_O3_STATS[AO_USED].fetch_add(1, Ordering::Relaxed);
    at
}

/// Queues again what could not be taken yet (used by `test_hooks`).
#[cfg(test)]
pub(super) fn ahead_o3_retry(up: *mut Unit) {
    with_ahead_o3(up, |a| {
        for (id, queue) in std::mem::take(&mut a.later) {
            a.queues[queue].push_back(id);
        }
    });
}

/// The slots of a popped batch that are still pinned in `AheadO3::working`: unpinned when it
/// drops, also by a panic that unwinds through it.
pub(super) struct AheadWorkingBatch {
    pub(super) up: *mut Unit,
    pub(super) ids: Vec<u32>,
}

impl Drop for AheadWorkingBatch {
    fn drop(&mut self) {
        if !self.ids.is_empty() {
            with_ahead_o3(self.up, |a| {
                for id in &self.ids {
                    a.working.remove(id);
                }
            });
        }
    }
}

/// The next candidate, most urgent queue first (used by `test_hooks`).
#[cfg(test)]
pub(super) fn ahead_o3_pop(up: *mut Unit) -> Option<(u32, usize)> {
    with_ahead_o3(up, |a| (0..a.queues.len()).find_map(|q| a.queues[q].pop_front().map(|id| (id, q))))
}

/// The next candidates, up to `max`, most urgent queue first, with their queues: popped and
/// pinned in `AheadO3::working` under one lock.
pub(super) fn ahead_o3_pop_batch(up: *mut Unit, max: usize) -> Option<(Vec<(u32, usize)>, AheadWorkingBatch)> {
    let mut batch: Vec<(u32, usize)> = Vec::new();
    with_ahead_o3(up, |a| {
        for q in 0..a.queues.len() {
            while batch.len() < max {
                let Some(id) = a.queues[q].pop_front() else { break };
                if !a.working.insert(id) {
                    if !batch.iter().any(|b| b.0 == id) {
                        // Another worker owns this pin. Retry the promotion after its work.
                        a.later.push((id, q));
                        a.later_state = None;
                    }
                    continue;
                }
                batch.push((id, q));
            }
        }
    });
    if batch.is_empty() {
        return None;
    }
    let ids = batch.iter().map(|b| b.0).collect();
    Some((batch, AheadWorkingBatch { up, ids }))
}

/// Evicts heavy O3 compile memos when run-ahead O3 reaches idle and no regular tier-ups are
/// queued or active. Returns true if memos were dropped or a settle was requested.
pub(super) fn ahead_o3_on_idle(up: *mut Unit) -> bool {
    if !queue::tiers().is_empty() || !TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
        return false;
    }
    let freed = evict_idle_compile_memos();
    let done = AHEAD_O3_STATS[AO_COMPILED].load(Ordering::Relaxed) + AHEAD_O3_STATS[AO_CACHED].load(Ordering::Relaxed);
    let progressed = with_ahead_o3(up, |a| std::mem::replace(&mut a.idle_settled, done) != done);
    if freed > 0 || progressed {
        crate::zone_alloc::burst_trim();
        crate::zone_alloc::slots_trim();
        crate::memstat::trim();
        crate::run::settle();
        true
    } else {
        false
    }
}

/// Rate-limited active memory reclamation during run-ahead O3 (at most once per
/// [`AHEAD_O3_RECLAIM_NS`]): triggers `SettleSweep` + allocator trims to keep working set tight;
/// when `evict_memos` is true (hard RAM pressure), also drops compile memos before pausing.
pub(super) fn ahead_o3_reclaim_pressure(up: *mut Unit, evict_memos: bool) -> bool {
    let now = wall_ns();
    let due = with_ahead_o3(up, |a| {
        if now.saturating_sub(a.last_reclaim_ns) >= AHEAD_O3_RECLAIM_NS {
            a.last_reclaim_ns = now;
            true
        } else {
            false
        }
    });
    if !due {
        return false;
    }
    if evict_memos {
        evict_idle_compile_memos();
    }
    crate::zone_alloc::burst_trim();
    crate::zone_alloc::slots_trim();
    crate::memstat::trim();
    crate::run::settle();
    true
}

/// The O3 worker's tick: starts run-ahead O3's threads once the foreground is quiet after
/// startup.
pub(super) unsafe fn ahead_o3_tick(up: *mut Unit) {
    if up.is_null() {
        return;
    }
    // the run's flag, else its session's option (`makepad test` of a file sets no flag)
    if !AHEAD_O3_ON.load(Ordering::Relaxed) {
        if !unit_session(up).runtime.ahead_o3 {
            return;
        }
        AHEAD_O3_ON.store(true, Ordering::Relaxed);
    }
    if ahead_o3_busy(0) || with_ahead_o3(up, |a| std::mem::replace(&mut a.started, true)) {
        return;
    }
    // Trigger a settle as run-ahead begins so cold startup RIR / type-side state clears rather
    // than pinning `rss_base` high and stacking `--ahead` growth on top of a pre-settle peak.
    crate::run::settle();
    let width = ahead_o3_width(makepad_cpu_budget::cores() as usize, unit_session(up).runtime.ahead_threads);
    AHEAD_O3_SINCE.store(wall_ns(), Ordering::Relaxed);
    let unit = up as usize;
    let _k = crate::zone_alloc::kept();
    for k in 0..width {
        let _ = crate::run_threads::spawn(&format!("run-ahead-o3-{k}"), move || {
            let _z = crate::zone_alloc::compiler_thread();
            ahead_o3_thread(unit as *mut Unit);
        });
    }
}

/// A count of `n` for a scope.
pub(super) struct Counted<'a>(pub(super) &'a std::sync::atomic::AtomicUsize);

impl<'a> Counted<'a> {
    pub(super) fn on(n: &'a std::sync::atomic::AtomicUsize) -> Self {
        n.fetch_add(1, Ordering::SeqCst);
        Counted(n)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) unsafe fn ahead_o3_thread(up: *mut Unit) {
    ensure_altstack();
    set_worker(true);
    makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
    let stopped = || SPEC_STOP.load(Ordering::SeqCst) || TIER_STOP.load(Ordering::SeqCst) || crate::preempt::is_stopped() || owner::exit_tid() != 0 || TIER_UNIT.load(Ordering::Acquire) != up;
    AHEAD_O3_TIDS.lock().unwrap_or_else(|e| e.into_inner()).push(crate::inspect::threads::self_os_id());
    // (this thread's last look found the memory bound)
    let mut full = false;
    let give_way = || stopped() || ahead_o3_foreground_busy(up) || ahead_o3_busy_now(up);
    while !stopped() {
        if ahead_o3_foreground_busy(up) || ahead_o3_busy_now(up) {
            if !AHEAD_O3_GAVE_WAY.swap(true, Ordering::Relaxed) {
                AHEAD_O3_STATS[AO_YIELDS].fetch_add(1, Ordering::Relaxed);
            }
            std::thread::sleep(TIER1_POLL);
            continue;
        }
        AHEAD_O3_GAVE_WAY.store(false, Ordering::Relaxed);
        // (the foreground is idle: finished stand-ins that waited long enough for a full batch)
        if ahead_o3_installs_due(up) {
            ahead_o3_flush_standins(up);
        }
        let now_rss = ahead_o3_resident(up, false);
        let settle_seq = crate::run::settle_completed();
        // Ratchet `rss_base` down whenever a settle/trim lowers the resident set, and re-anchor
        // `settled_rss` after each completed settle so periodic settles keep working set tight
        // without freezing `--ahead` when permanent JIT code legitimately grows.
        let (base, settled_rss) = with_ahead_o3(up, |a| {
            if a.last_settle_seq != settle_seq {
                a.last_settle_seq = settle_seq;
                if now_rss > 0 {
                    a.settled_rss = now_rss;
                }
            }
            if now_rss > 0 {
                if a.rss_base == 0 || now_rss < a.rss_base {
                    a.rss_base = now_rss;
                }
                if a.settled_rss == 0 || now_rss < a.settled_rss {
                    a.settled_rss = now_rss;
                }
            }
            (a.rss_base, a.settled_rss)
        });
        let ram = crate::stack::physical_memory() as u64;
        if ahead_o3_ram_full(settled_rss, now_rss, ram) {
            ahead_o3_reclaim_pressure(up, false);
        }
        if ahead_o3_hard_ram_full(base, now_rss, ram) {
            let reclaimed = ahead_o3_reclaim_pressure(up, true);
            let after_rss = if reclaimed { ahead_o3_resident(up, true) } else { now_rss };
            if ahead_o3_hard_ram_full(base, after_rss, ram) {
                if !std::mem::replace(&mut full, true) {
                    AHEAD_O3_STATS[AO_PAUSED_RAM].fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(W0_IDLE);
                continue;
            }
        }
        full = false;
        let job = compile_job();
        // (counted before the pop: another thread that finds the queues empty sees the item)
        let working = Counted::on(&AHEAD_O3_WORKING);
        if let Some((batch, pin)) = ahead_o3_pop_batch(up, AHEAD_STEP_BATCH) {
            // Only off-owner builds sample RSS here. A warm batch links in the publish.
            let give_way = || give_way() || ahead_o3_hard_ram_full(base, ahead_o3_resident(up, false), ram);
            // (a panic outside a candidate's own work: the batch's pins go with it)
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ahead_o3_run_batch(up, &batch, pin, &give_way)));
            continue;
        }
        drop(working);
        if wall_ns() < AHEAD_O3_NEXT_SCAN.load(Ordering::SeqCst) || AHEAD_O3_SCANNING.swap(true, Ordering::SeqCst) {
            drop(job);
            let active_work = AHEAD_O3_WORKING.load(Ordering::SeqCst) != 0 || AHEAD_O3_SCANNING.load(Ordering::SeqCst);
            std::thread::sleep(if active_work { AHEAD_O3_WAIT } else { TIER1_POLL });
            continue;
        }
        let retry_state = (
            AHEAD_O3_STATS[AO_COMPILED].load(Ordering::Relaxed) + AHEAD_O3_STATS[AO_CACHED].load(Ordering::Relaxed),
            COMPILED_FNS.load(Ordering::Relaxed) + TIER1_INSTALLS.load(Ordering::Relaxed),
            crate::borrowck::lazy::checked(),
            PATCH_EPOCH.load(Ordering::Relaxed),
        );
        let more = owner::publish(|| with_ahead_o3(up, |a| {
            // Wake parked `a.later` items whenever new verdicts, builds, or patches arrived.
            if !a.later.is_empty() && a.later_state != Some(retry_state) {
                a.later_state = Some(retry_state);
                for (id, queue) in std::mem::take(&mut a.later) {
                    a.queues[queue].push_back(id);
                }
            }
            (&*up).ahead_o3_scan(a)
        }));
        // a whole pass, every item done and nothing left: drain retryable `a.later` items when
        // anything progressed, otherwise report idle and reclaim compile memos + uncalled ahead
        // RIRs cleanly (leaving still-blocked `a.later` items parked off `a.queues` so
        // `SettleSweep` does not keep thousands of transitive callees pinned while idle).
        // (the stand-ins still queued are kept before the pass can count as done, unless the
        // foreground wants the owner: then they wait, and so does the idle report)
        if !give_way() {
            ahead_o3_flush_standins(up);
        }
        let idle = !more && AHEAD_O3_WORKING.load(Ordering::SeqCst) == 0 && with_ahead_o3(up, |a| a.queues.iter().all(|q| q.is_empty()) && a.pending_installs.is_empty());
        if idle {
            let requeued = with_ahead_o3(up, |a| {
                if !a.later.is_empty() && a.later_state != Some(retry_state) {
                    a.later_state = Some(retry_state);
                    for (id, queue) in std::mem::take(&mut a.later) {
                        a.queues[queue].push_back(id);
                    }
                    true
                } else {
                    false
                }
            });
            if !requeued {
                if AHEAD_O3_STATS[AO_COMPILED].load(Ordering::Relaxed) > 0 {
                    owner::publish(|| {
                        let u = &mut *up;
                        if let Some(c) = u.cache.as_mut() {
                            c.record_ahead_persisted(crate::layout::root_crate());
                        }
                    });
                }
                ahead_o3_report(up);
                ahead_o3_on_idle(up);
                AHEAD_O3_NEXT_SCAN.store(wall_ns() + W0_IDLE.as_nanos() as u64, Ordering::SeqCst);
            }
        }
        AHEAD_O3_SCANNING.store(false, Ordering::SeqCst);
    }
}

/// RELAX_O3_STATS: the counters each time there is nothing left to do (a test run ends without the
/// O3 report).
pub(super) fn ahead_o3_report(up: *mut Unit) {
    let done: u64 = [AO_COMPILED, AO_CACHED, AO_USED].iter().map(|&k| AHEAD_O3_STATS[k].load(Ordering::Relaxed)).sum();
    if tier1_stats_on() && with_ahead_o3(up, |a| std::mem::replace(&mut a.reported, done) != done) {
        if let Some(line) = ahead_o3_line() {
            eprintln!("relax o3-stats: {line} (idle at {:.0} ms after its start)", wall_ns().saturating_sub(AHEAD_O3_SINCE.load(Ordering::Relaxed)) as f64 / 1e6);
        }
    }
}

/// The run's level (the driver sets it from `--ahead=` / RELAX_AHEAD before main).
pub fn set_ahead_level(l: crate::options::AheadLevel) {
    AHEAD_LEVEL.store(l as u8, Ordering::Relaxed);
}

pub fn ahead_level() -> crate::options::AheadLevel {
    match AHEAD_LEVEL.load(Ordering::Relaxed) {
        0 => crate::options::AheadLevel::Minimal,
        2 => crate::options::AheadLevel::AotMax,
        3 => crate::options::AheadLevel::AotMin,
        _ => crate::options::AheadLevel::Balanced,
    }
}

/// What a level allows (see the section comment).
pub(crate) struct AheadPolicy {
    /// callees of built code are speculated (spec_enqueue_calls)
    pub(super) spec_calls: bool,
    /// cached callees of linked code, and the previous run's post-present manifest, are linked ahead
    pub(super) spec_cached: bool,
    /// speculation depth (None: RELAX_SPEC_DEPTH)
    pub(super) spec_depth: Option<u8>,
    /// from this depth on only fall-through calls (None: RELAX_SPEC_HOT_FROM)
    pub(super) spec_hot_from: Option<u8>,
    /// fn pointers and vtables of code that ran are followed
    pub(super) spec_dyn: bool,
    /// built-ahead results nobody called expire (RELAX_SPEC_TTL_MS)
    pub(super) spec_expire: bool,
    /// ahead checks after the first present
    pub(super) ahead_after_present: bool,
    /// the program's teardown is built ahead
    pub(super) teardown: bool,
    /// Gandalf checks every body of the app, not only the ones that ran
    pub(super) borrowck_discovery: bool,
    /// the previous run's startup fns are compiled on a worker
    pub(crate) last_run: bool,
    /// an O3 queue entry whose code no longer runs at the threshold's rate leaves at its pick
    /// (o3_pick_cold); an AOT level builds every entry
    pub(super) o3_cold_leaves: bool,
    /// an AOT level: builds made during a UI burst have their callees speculated after it
    /// (aot_drain), speculation does not follow only the fall-through path on battery
    pub(super) aot: bool,
}

pub(crate) fn ahead_policy() -> &'static AheadPolicy {
    use crate::options::AheadLevel;
    const MINIMAL: AheadPolicy = AheadPolicy {
        spec_calls: false, spec_cached: false, spec_depth: Some(0), spec_hot_from: Some(0), spec_dyn: false, spec_expire: true,
        ahead_after_present: false, teardown: false, borrowck_discovery: false, last_run: false, o3_cold_leaves: true,
        aot: false,
    };
    const BALANCED: AheadPolicy = AheadPolicy {
        spec_calls: true, spec_cached: true, spec_depth: None, spec_hot_from: None, spec_dyn: true, spec_expire: true,
        ahead_after_present: true, teardown: false, borrowck_discovery: false, last_run: false, o3_cold_leaves: true,
        aot: false,
    };
    const AOT_MAX: AheadPolicy = AheadPolicy {
        spec_calls: true, spec_cached: true, spec_depth: Some(AOT_DEPTH), spec_hot_from: Some(AOT_DEPTH), spec_dyn: true, spec_expire: false,
        ahead_after_present: true, teardown: true, borrowck_discovery: true, last_run: true, o3_cold_leaves: false,
        aot: true,
    };
    const AOT_MIN: AheadPolicy = AheadPolicy {
        spec_calls: true, spec_cached: true, spec_depth: Some(AOT_DEPTH), spec_hot_from: Some(AOT_DEPTH), spec_dyn: true, spec_expire: false,
        ahead_after_present: true, teardown: true, borrowck_discovery: true, last_run: true, o3_cold_leaves: false,
        aot: true,
    };
    match ahead_level() {
        AheadLevel::Minimal => &MINIMAL,
        AheadLevel::Balanced => &BALANCED,
        AheadLevel::AotMax => &AOT_MAX,
        AheadLevel::AotMin => &AOT_MIN,
    }
}

/// aot: speculation follows every call of what it built (a depth no call chain reaches)
pub(super) const AOT_DEPTH: u8 = 250;

/// Whether Gandalf's whole-app discovery runs (the level's policy).
pub(crate) fn borrowck_discovery() -> bool {
    ahead_policy().borrowck_discovery
}

/// RELAX_SPEC_HOT=1: speculate only on the fall-through path's calls
/// Default: fall-through only while the machine runs on battery (less work built ahead that
/// is never called), every warm call on mains power. RELAX_SPEC_HOT=1/0 overrides.
pub fn spec_hot_only(options: &crate::options::Options) -> bool {
    options.spec_hot.unwrap_or_else(|| !ahead_policy().aot && on_battery())
}

/// Is the machine running on battery power (read once, at the first speculation)?
pub fn on_battery() -> bool {
    os::proc::on_battery()
}

/// RELAX_SPEC_HOT_FROM=n: from depth n on only fall-through calls are speculated (default 2)
pub(super) fn spec_hot_from(options: &crate::options::Options) -> u8 {
    ahead_policy().spec_hot_from.unwrap_or(options.spec_hot_from)
}

pub(super) fn spec_depth_max(options: &crate::options::Options) -> u8 {
    ahead_policy().spec_depth.unwrap_or(options.spec_depth)
}

/// a worker's front whose build another thread took over while it was suspended
/// a background front that gave way to a program thread's request (queued again)
pub(super) const YIELDED: &str = "(background build gave way)";

/// Slots queued to be built ahead (postframe::ahead_progress).
pub(crate) fn ahead_queued() -> u64 {
    let counts = queue::counts();
    (counts[0] + counts[3]) as u64
}

pub(crate) fn ahead_running() -> u64 {
    let running = queue::running();
    (running[0] + running[3]) as u64
}

/// Queues the not-inlined direct callees of slot `id` (lock held), one level deeper.
pub(super) unsafe fn spec_enqueue(up: *mut Unit, id: u32, depth: u8) {
    if matches!((&*up).fns[id as usize].key, FnKey::Ctfe(_)) { return; }
    if pipelined() && defer_startup_root(up, id, depth) { return; }
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    if !pipelined() || depth >= spec_depth_max(options) {
        return;
    }
    let u = &mut *up;
    let rir = match &u.fns[id as usize].rir {
        Some(r) => r.clone(),
        None => return,
    };
    spec_enqueue_calls(up, id, &rir, &[], depth);
}

pub(super) fn note_entered(_u: &Unit, id: u32) {
    relax_codegen::fncost::event("call", id);
}

/// A slot's key that stays the same across runs, and across edits that do not touch the fn
/// (the startup manifest, cache keys): a fn instance is its def path (Program::hint_path) plus its type arguments,
/// a closure its parent's key plus `{closure#n}` (n-th closure of its owner fn), glue its type;
/// closure types inside are named the same way (the explicit stable_closures formatting mode).
pub fn slot_key(u: &Unit, id: u32) -> String {
    slot_key_inner(u, id)
}

pub(super) fn slot_key_inner(u: &Unit, id: u32) -> String {
    let f = &u.fns[id as usize];
    match &f.key {
        FnKey::Inst(d, args) => {
            let mut k = crate::program::hint_path(&u.prog, *d);
            if !args.is_empty() {
                let a: Vec<String> = args.iter().map(|t| crate::typeck::ty_to_string(true, &u.prog, &u.tcx, *t)).collect();
                k.push('<');
                k.push_str(&a.join(", "));
                k.push('>');
            }
            k
        }
        // the parent slot's key carries the instance; the closure's name its owner and ordinal
        FnKey::Closure(file, e, parent) => {
            let mut owner = *parent;
            let def = loop {
                match &u.fns[owner as usize].key {
                    FnKey::Inst(d, _) => break Some(*d),
                    FnKey::Closure(_, _, p) if *p != owner => owner = *p,
                    _ => break None,
                }
            };
            let name = crate::program::stable_closure_name(&u.prog, *file, *e, def);
            let tail = name.rsplit("::").next().unwrap_or(&name).to_string();
            format!("{}::{}", slot_key_inner(u, *parent), tail)
        }
        FnKey::Shim(shim) => crate::lower::shim_name(&u.prog, &u.tcx, shim),
        FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(*g) => format!("drop_plan:{:016x}", crate::lower::drop_plan::plan_digest(u, crate::jit::drop_plan_id(*g))),
        FnKey::Glue(g, t) => format!("glue{}<{}>", g, crate::typeck::ty_to_string(true, &u.prog, &u.tcx, *t)),
        FnKey::Sandbox(b) if *b == u32::MAX => "sandbox<invalid>".to_string(),
        FnKey::Sandbox(b) => format!("sandbox<{}>", slot_key(u, *b)),
        FnKey::Plain(b) => format!("plain<{}>", slot_key(u, *b)),
        FnKey::Ctfe(b) => format!("ctfe<{}>", slot_key(u, *b)),
    }
}

/// The cold blocks of `func`: they end in `unreachable` (after a diverging call), call a
/// panic / failure / formatting path, or lead only to cold blocks -- error paths the program
/// rarely takes. Speculation does not build their callees ahead, and O1 does not build them as
/// inline candidates (rustc's inliner skips cleanup blocks, inline.rs process_blocks).
pub(super) fn cold_blocks(u: &Unit, func: &relax_backend::rir::Func) -> Vec<bool> {
    use relax_backend::rir::{Callee, Inst, Term};
    let mut cold: Vec<bool> = func.blocks.iter().map(|b| {
        matches!(b.term, Term::Unreachable)
            || b.insts.iter().any(|i| matches!(i, Inst::Call(Callee::Fn(c), _, _) if is_cold_fn(u, *c)))
    }).collect();
    loop {
        let mut changed = false;
        for (bi, b) in func.blocks.iter().enumerate() {
            if cold[bi] {
                continue;
            }
            let all_cold = match &b.term {
                Term::Jump(t) => cold[*t as usize],
                Term::Branch(_, t, f) => cold[*t as usize] && cold[*f as usize],
                _ => false,
            };
            if all_cold {
                cold[bi] = true;
                changed = true;
            }
        }
        if !changed {
            return cold;
        }
    }
}

/// Whether speculation follows fn pointers and vtables, not only direct calls (the level's policy).
pub(super) fn spec_dyn() -> bool {
    ahead_policy().spec_dyn
}

/// aot: once the UI's burst is over, the callees of the slots built during it are speculated (any
/// thread; the monitor's tick).
pub fn aot_drain() {
    if !ahead_policy().aot || ui_burst() || startup_phase() {
        return;
    }
    let roots = std::mem::take(&mut *AOT_DEFERRED.lock().unwrap_or_else(|e| e.into_inner()));
    if roots.is_empty() {
        return;
    }
    let _job = compile_job();
    owner::publish(|| {
        let up = SPEC_UNIT.load(Ordering::Acquire);
        if SPEC_STOP.load(Ordering::SeqCst) || up.is_null() {
            return;
        }
        for (unit, id, depth) in roots {
            if unit == up as usize && (id as usize) < unsafe { (&*up).fns.len() } {
                unsafe { spec_enqueue(up, id, depth) };
            }
        }
    });
}

/// Queues the slots `func` (slot `id`'s RIR) calls (but not `skip`) at depth + 1 (lock held).
pub(super) unsafe fn spec_enqueue_calls(up: *mut Unit, id: u32, func: &relax_backend::rir::Func, skip: &[u32], depth: u8) {
    if matches!((&*up).fns[id as usize].key, FnKey::Ctfe(_)) { return; }
    if startup_phase() || !ahead_policy().spec_calls { return; }
    // nor in a burst of the UI thread's lazy compiles after the present: the ahead helpers check
    // and lower the callees its builds make (cheaper than whole speculative builds, of which
    // a burst called few: 119 of 14.9k compiles in a large app's first 10 s after present on a cold start);
    // aot speculates them after the burst (aot_drain)
    if ui_burst() {
        if ahead_policy().aot {
            SPEC_UNIT.store(up, Ordering::Release);
            crate::zone_alloc::kept_with(|| AOT_DEFERRED.lock().unwrap_or_else(|e| e.into_inner()).push((up as usize, id, depth)));
        }
        return;
    }
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    if !pipelined() || depth >= spec_depth_max(options) {
        return;
    }
    use relax_backend::rir::{Callee, Inst, Term};
    let u = &mut *up;
    let nb = func.blocks.len();
    let cold = cold_blocks(u, func);
    // the fall-through path: from the entry, jumps, and at a branch its first warm target;
    // its callees go first in the queue
    let mut hot = vec![false; nb];
    let mut b = 0usize;
    while b < nb && !hot[b] && !cold[b] {
        hot[b] = true;
        b = match &func.blocks[b].term {
            Term::Jump(t) => *t as usize,
            Term::Branch(_, t, f) => {
                if !cold[*t as usize] {
                    *t as usize
                } else {
                    *f as usize
                }
            }
            _ => break,
        };
    }
    let mut front = Vec::new();
    let mut back = Vec::new();
    let dyn_on = spec_dyn() && depth + 1 < spec_hot_from(options);
    let mut dyn_refs: Vec<u32> = Vec::new();
    let mut seen_dyn = crate::fxhash::HashSet::default();
    // the data objects walked for this function: one walk each, however many sites name them
    let mut seen_objs = crate::fxhash::HashSet::default();
    for (bi, b) in func.blocks.iter().enumerate() {
        if cold[bi] {
            SPEC_COLD_SKIPPED.fetch_add(b.insts.iter().filter(|i| matches!(i, Inst::Call(Callee::Fn(_), _, _))).count() as u64, Ordering::Relaxed);
            continue;
        }
        for i in &b.insts {
            // what it calls, and (spec_dyn) the fns it can reach through data: fn pointers it takes,
            // the methods of the vtables it makes (a widget's draw / event paths, which the program
            // reaches only through `dyn`)
            dyn_refs.clear();
            let direct = match i {
                Inst::Call(Callee::Fn(c), _, _) => Some(*c),
                Inst::FnAddr(_, c) if dyn_on => { dyn_refs.push(*c); None }
                Inst::Addr(_, sym) if dyn_on => {
                    match u.syms.kind(sym.id) {
                        Some(crate::syms::SymKind::Thunk(c)) => dyn_refs.push(c),
                        Some(crate::syms::SymKind::Data(d)) => crate::syms::obj_thunks_seen(u, vec![d], &mut dyn_refs, true, &mut seen_objs),
                        _ => {}
                    }
                    None
                }
                _ => None,
            };
            for &c in direct.iter().chain(dyn_refs.iter()) {
                let is_dyn = direct.is_none();
                let c = &c;
                if skip.contains(c) || is_dyn && !seen_dyn.insert(*c) {
                    continue;
                }
                let f = &u.fns[*c as usize];
                if f.compiled || f.spec.is_some() || f.inflight.load(Ordering::Acquire) || f.building || f.build_err.is_some() || f.spec_depth <= depth + 1 {
                    continue;
                }
                // drop / clone glue is not built ahead: most of it sits on scope exits of
                // values that are never live (None, moved-out), and it is cheap on demand
                let ok = match &f.key {
                    FnKey::Inst(d, _) => u.prog.def(*d).kind != DefKind::ForeignFn,
                    FnKey::Closure(cf, _, parent) => u.has_body(*parent, *cf),
                    FnKey::Shim(_) | FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => false,
                };
                if !ok {
                    continue;
                }
                // deeper levels follow only the fall-through path (they are a guess on a guess);
                // what is reachable through data only from the code that ran
                if (!hot[bi] || is_dyn) && (spec_hot_only(options) || depth + 1 >= spec_hot_from(options)) {
                    continue;
                }
                u.fns[*c as usize].spec_depth = depth + 1;
                if hot[bi] && !is_dyn {
                    front.push(*c);
                } else {
                    back.push(*c);
                }
            }
        }
    }
    mark_spec_cached(u, &front);
    mark_spec_cached(u, &back);
    for id in front.into_iter().chain(back) { queue::spec(up as usize, id); }
}

pub(super) fn skip_initializer_seed(u: &Unit, id: u32) -> bool {
    // Native anonymous const bodies have the same demand-evaluation boundary.
    if matches!(u.fns[id as usize].key, FnKey::Inst(d, _) if matches!(u.prog.def(d).kind, DefKind::Static | DefKind::Const | DefKind::AssocConst | DefKind::AnonConst)) {
        SEED_INITIALIZERS_SKIPPED.fetch_add(1, Ordering::Relaxed);
        true
    } else { false }
}

/// Queues `ids` for ahead-of-call compiles (lock held), behind what speculation queued: a
/// startup manifest. Seeds do not fan out further
/// (their depth is the speculation limit); slots already built or queued are skipped.
pub unsafe fn spec_seed(up: *mut Unit, ids: &[u32]) {
    for &id in ids { relax_codegen::fncost::hint(id); }
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    if !pipelined() {
        return;
    }
    SPEC_UNIT.store(up, Ordering::Release);
    let u = &mut *up;
    let max = spec_depth_max(options);
    let mut add = Vec::new();
    for &id in ids {
        if skip_initializer_seed(u, id) || matches!(u.fns[id as usize].key, FnKey::Ctfe(_)) { continue; }
        let f = &mut u.fns[id as usize];
        if f.building {
            SEED_RECURSIVE_SKIPPED.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        f.baseline_hint.store(true, Ordering::Relaxed);
        if f.compiled || f.spec.is_some() || f.inflight.load(Ordering::Acquire) || f.building || f.build_err.is_some() || f.spec_depth != u8::MAX {
            continue;
        }
        f.spec_depth = max;
        add.push(id);
    }
    if add.is_empty() {
        return;
    }
    let probe = cpu_ns();
    mark_spec_cached(u, &add);
    SEED_PROBE_NS.fetch_add(cpu_ns() - probe, Ordering::Relaxed);
    SEED_QUEUED.fetch_add(add.len() as u64, Ordering::Relaxed);
    for id in add { queue::spec(up as usize, id); }
}

pub(super) const AHEAD_QUIET_NS: u64 = 2_000_000_000;

/// aot-max / aot-min: once the ahead set is fully built, one line says so ("ahead complete: N
/// fns, T s"); its products are in the warm cache by then (the monitor's mid-run cache writes,
/// spill_cache), so a quit halfway keeps what was built. The monitor's tick calls this.
pub fn ahead_complete_tick() {
    if !ahead_policy().aot || AHEAD_COMPLETE.load(Ordering::Relaxed) || !FIRST_PRESENT.load(Ordering::Acquire) || startup_phase() {
        return;
    }
    let fns = COMPILED_FNS.load(Ordering::Relaxed) + TIER1_INSTALLS.load(Ordering::Relaxed);
    let activity = fns + crate::borrowck::lazy::checked();
    let now = wall_ns();
    let mut seen = AHEAD_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.0 != activity {
        *seen = (activity, now);
        return;
    }
    drop(seen);
    // one lock at a time (each its own statement: no two held together)
    let spec = queue::counts()[3];
    let tier = queue::tiers().len();
    let tier_active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).len();
    let deferred = AOT_DEFERRED.lock().unwrap_or_else(|e| e.into_inner()).len();
    let checks = crate::borrowck::lazy::queued();
    let queued = spec + tier + tier_active + deferred + checks > 0
        || TEARDOWN_RUNNING.load(Ordering::SeqCst)
        || BG_ACTIVE.load(Ordering::SeqCst) > JOB_DEPTH.with(|d| (d.get() > 0) as u32);
    let since = AHEAD_SEEN.lock().unwrap_or_else(|e| e.into_inner()).1;
    if queued || now.saturating_sub(since) < AHEAD_QUIET_NS {
        return;
    }
    AHEAD_COMPLETE.store(true, Ordering::Relaxed);
    let t = crate::clock::ms_since_start() as f64 / 1e3 - AHEAD_QUIET_NS as f64 / 1e9;
    eprintln!("relax: ahead complete ({}): {} fns, {:.1} s", ahead_level().name(), fns, t);
}

/// Calls below a drop glue followed when preparing teardown (Drop impls and what they call:
/// `<Vec as Drop>::drop` -> its element loop, a platform's `Drop` -> its destroy fns).
pub(super) const TEARDOWN_DEPTH: u8 = 3;

/// Builds the program's teardown ahead, on a background thread once the first frame is up: the
/// drop glue of every type the program has named so far (the locals main and the event loop
/// hold, the types made into trait objects -- a widget tree, the event handler closure), the
/// glue they reach and the Drop impls they call, a few calls deep. A quit otherwise compiles
/// all of it on the quitting thread (Calculator cold: ~1,600 builds, ~0.5 s, before the
/// process can end). Each build is an ordinary speculative one (compile_split): the first call
/// installs it, the disk cache records it. They are kept past RELAX_SPEC_TTL_MS (spec_state 4):
/// teardown runs once, at the end. As a speculative worker's, each build takes the unit lock
/// only when no thread waits for it (lock_bg), at a lowered priority; the thread stops at exit.
pub unsafe fn prepare_teardown(up: *mut Unit) {
    if !pipelined() || test_harness_mode() || !ahead_policy().teardown {
        return;
    }
    struct P(*mut Unit);
    unsafe impl Send for P {}
    let p = P(up);
    { let _k = crate::zone_alloc::kept();
    TEARDOWN_RUNNING.store(true, Ordering::SeqCst);
    let _ = crate::run_threads::spawn("run-teardown", move || { let _z = crate::zone_alloc::compiler_thread();
        struct Done;
        impl Drop for Done { fn drop(&mut self) { TEARDOWN_RUNNING.store(false, Ordering::SeqCst); } }
        let _done = Done;
        let p = p;
        let up = p.0;
        ensure_altstack();
        set_worker(true);
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        let stopped = || SPEC_STOP.load(Ordering::SeqCst) || crate::preempt::is_stopped() || owner::exit_tid() != 0;
        let c0 = cpu_ns();
        let mut seen: crate::fxhash::HashSet<u32> = Default::default();
        let mut work: Vec<(u32, u8)> = Vec::new();
        let warm_image = owner::publish(|| (&*up).cache.as_ref().is_some_and(|c| c.has_startup_image()));
        let mut scanned = 0usize;
        let mut built = 0u64;
        loop {
            if stopped() {
                break;
            }
            if work.is_empty() {
                // the drop glue slots made since the last scan (by the program or by the
                // builds below): new roots
                owner::publish(|| {
                    let u = &*up;
                    for id in scanned..u.fns.len() {
                        if matches!(u.fns[id].key, FnKey::Glue(g, _) if crate::jit::is_drop_glue(g)) && seen.insert(id as u32) {
                            work.push((id as u32, 0));
                        }
                    }
                    scanned = u.fns.len();
                });
                if work.is_empty() {
                    break;
                }
                work.reverse();
            }
            let Some((id, depth)) = work.pop() else { continue };
            if warm_image && !owner::publish(|| {
                let u = &mut *up;
                u.has_stored_entry(id) || u.cache.as_ref().is_some_and(|c| c.has_stored_alias(u, id))
            }) { continue; }
            let _job = compile_job();
            // the body's type check off the lock, as a speculative worker's (the slot table is
            // read only under the lock: it grows)
            if !(&*up).spec_cached.contains(&id) {
                typeck_ahead_slot(up, id);
            }
            if stopped() {
                break;
            }
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let fresh = owner::publish(|| {
                    let f = &(&*up).fns[id as usize];
                    !(f.compiled || f.spec.is_some() || f.inflight.load(Ordering::Acquire) || f.building || f.build_err.is_some())
                });
                if fresh && !spec_build(up, id) {
                    // gave way to a program thread: again later
                    work.push((id, depth));
                    return;
                }
                owner::publish(|| {
                    let u = &mut *up;
                    if fresh && u.fns[id as usize].spec_state == 1 {
                        u.fns[id as usize].spec_state = 4;
                        built += 1;
                    }
                    // what it calls (its optimised body: calls O1 inlined are gone): glue at any
                    // depth, other fns a few calls below the nearest glue; not the cold ones
                    let u = &*up;
                    let Some(rir) = u.fns[id as usize].rir.clone() else { return };
                    for b in &rir.blocks {
                        for i in &b.insts {
                            let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) = i else { continue };
                            let c = *c;
                            let d = match &u.fns[c as usize].key {
                                FnKey::Glue(g, _) if crate::jit::is_drop_glue(*g) => 0,
                                FnKey::Inst(d, _) if u.prog.def(*d).kind != DefKind::ForeignFn => depth + 1,
                                FnKey::Closure(cf, _, parent) if u.has_body(*parent, *cf) => depth + 1,
                                _ => continue,
                            };
                            let f = &u.fns[c as usize];
                            if d > TEARDOWN_DEPTH || f.compiled || f.spec.is_some() || is_cold_fn(u, c) || skip_initializer_seed(u, c) || !seen.insert(c) {
                                continue;
                            }
                            work.push((c, d));
                        }
                    }
                });
            }));
            if r.is_err() {
                SPEC_PANICS.fetch_add(1, Ordering::Relaxed);
            }
        }
        TEARDOWN_STATS[0].fetch_add(built, Ordering::Relaxed);
        TEARDOWN_STATS[1].fetch_add(cpu_ns() - c0, Ordering::Relaxed);
        if crate::run::VERBOSE.load(Ordering::Relaxed) {
            eprintln!("relax teardown: {} slots built ahead ({} looked at), cpu {:.0} ms{}", built, seen.len(), (cpu_ns() - c0) as f64 / 1e6, if stopped() { " (stopped at exit)" } else { "" });
        }
    });
    }
}

/// A speculative result of slot `id` is ready: it expires if not called within the TTL -- unless
/// the slot was seeded (`spec_seed`: the previous run's post-present manifest, a live edit's
/// pending slots): that code ran before and is kept until its call, however late (JITLOOP-B:
/// an app's warm Play 30 s after the launch re-linked ~16k expired manifest slots on the UI
/// thread, 0.5-0.9 s blocks).
pub(super) fn note_spec_built(options: &crate::options::Options, u: &Unit, id: u32) {
    if u.fns[id as usize].baseline_hint.load(Ordering::Relaxed) {
        return;
    }
    if spec_ttl_ns(options) != 0 && ahead_policy().spec_expire {
        SPEC_BUILT.lock().unwrap().push((id, wall_ns()));
    }
}

pub fn spec_ttl_ns(options: &crate::options::Options) -> u64 {
    options.spec_ttl_ms * 1_000_000
}

/// Drops speculative results older than the TTL that were never called (their code, and their
/// RIR when no build inlined it and none is using it now): the slot is back to "not built"
/// and compiles on its first call. Only when the unit lock is free right now (never waits).
pub fn expire_spec(options: &crate::options::Options) {
    if let Some((now, ttl)) = spec_expiry_due(options) {
        // what it took is freed here, off the owner
        drop(owner::publish(|| expire_spec_now(now, ttl)));
    }
}

/// (now, ttl) when the oldest speculative result is past its TTL.
pub(super) fn spec_expiry_due(options: &crate::options::Options) -> Option<(u64, u64)> {
    // The startup manifest's slots are preparation for this frame. Do not discard them before
    // it arrives and make the main thread compile them again. Normal TTL
    // accounting resumes at the first present, including time already spent waiting. A
    // headless program (released on quiet, startup_main) keeps what it built.
    if startup_phase() || !FIRST_PRESENT.load(Ordering::Acquire) { return None; }
    let ttl = spec_ttl_ns(options);
    if ttl == 0 || !ahead_policy().spec_expire {
        return None;
    }
    let now = wall_ns();
    let g = SPEC_BUILT.lock().unwrap();
    if g.first().map_or(true, |x| now.saturating_sub(x.1) < ttl) {
        return None;
    }
    Some((now, ttl))
}

/// The sweep (on the owner): speculative code older than the TTL and never called goes. What it
/// takes from the slots comes back, to be freed off the owner.
pub(super) fn expire_spec_now(now: u64, ttl: u64) -> ExpiredSpec {
    let mut out = ExpiredSpec::default();
    let up = SPEC_UNIT.load(Ordering::Acquire);
    if up.is_null() {
        return out;
    }
    let u = unsafe { &mut *up };
    let mut g = SPEC_BUILT.lock().unwrap();
    let cut = g.partition_point(|x| now.saturating_sub(x.1) >= ttl);
    let (mut n, mut bytes) = (0u64, 0u64);
    for &(id, _) in &g[..cut] {
        if id as usize >= u.fns.len() {
            continue;
        }
        let f = &mut u.fns[id as usize];
        if f.compiled || f.spec_state != 1 || f.inflight.load(Ordering::Acquire) || f.building {
            continue;
        }
        if let Some(spec) = f.spec.take() {
            u.reload_specs.remove(&id);
            bytes += (std::mem::size_of::<SpecCode>() + spec.code.capacity() + spec.map.capacity() * 16 + spec.relocs.capacity() * std::mem::size_of::<relax_backend::rir::RelocAt>()) as u64;
            out.code.push(spec);
            f.spec_state = 3;
            n += 1;
            if f.history().inlined_into.is_empty() {
                f.normal_rir = None;
                f.lowering = None;
                if let Some(r) = f.rir.take() {
                    bytes += relax_codegen::opt::inst_count(&r) as u64 * 80;
                    out.rir.push(r);
                }
            }
        }
    }
    g.drain(..cut);
    SPEC_EXPIRED[0].fetch_add(n, Ordering::Relaxed);
    SPEC_EXPIRED[1].fetch_add(bytes, Ordering::Relaxed);
    out
}

pub(super) fn run_spec(unit: usize, id: u32) {
    set_worker(true);
        let _job = compile_job();
        let up = SPEC_UNIT.load(Ordering::Acquire);
        if up as usize != unit || SPEC_STOP.load(Ordering::Acquire) { return; }
        // the unit the queue was for was retired (retire_unit)
        if up.is_null() {
            return;
        }
        // This also covers disk-manifest and callee speculation, not only explicit hints.
        if unsafe { skip_initializer_seed(&*up, id) } { return; }
        // a panic escaping the build (outside its own catch_unwind) must not leave the unit
        // lock held by a thread that is gone: every lazy compile would wait for it forever
        let _census_context = unsafe { (&*up).exec_context(false) };
        let _cost = relax_codegen::fncost::Record::new(id, 0, relax_codegen::fncost::spec_origin(id));
        let _startup = StartupCompile::new();
        if !unsafe { (&*up).spec_cached.contains(&id) } {
            unsafe { typeck_ahead_slot(up, id) };
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { spec_build(up, id) }));
        // (compiles only: a warm-cache link ahead is not a function built -- the warm-up hint and
        // the ring said "N functions" for a warm start's manifest links)
        if FIRST_PRESENT.load(Ordering::Relaxed) && matches!(r, Ok(true)) && SPEC_BACK_RAN.with(|b| b.get()) {
            crate::postframe::AHEAD_DONE.fetch_add(1, Ordering::Relaxed);
        }
        match r {
            // gave way to a program thread: first in line again
            Ok(false) => queue::spec(unit, id),
            Ok(true) => {}
            Err(p) => {
                SPEC_PANICS.fetch_add(1, Ordering::Relaxed);
                spec_dropped(unit, id, || format!("a panic escaped its build: {}", payload_text(&*p)));
            }
        }
}

/// A speculative build of slot `id` ended without its code (`why`, made only when someone looks):
/// nothing builds it again until something calls it. A flight recorder event; and (tests) the
/// answer to a test waiting for that build at BACK_END_GATE that it will not come.
pub(super) fn spec_dropped(unit: usize, id: u32, why: impl FnOnce() -> String) {
    #[cfg(test)]
    if matches!(BACK_END_GATE.load(Ordering::SeqCst), 1 | 3) {
        BACK_END_STOPPED.0.lock().unwrap_or_else(|e| e.into_inner()).push((unit, id, why()));
        BACK_END_STOPPED.1.notify_all();
        return;
    }
    if crate::inspect::flightrec::on() {
        crate::inspect::flightrec::event("compile.spec_dropped", &format!("#{id} {}", why()), id as u64, unit as u64);
    }
}

/// spec_build's take gave up (take_prefronted, its reason in TAKE_DROP): counted by the reason.
pub(super) fn spec_take_dropped(unit: usize, id: u32) {
    let (td, af, slot) = TAKE_DROP.try_with(|d| d.get()).unwrap_or((TD_ROUNDS, AF_OK, u32::MAX));
    SPEC_TAKE_DROPS[td as usize].fetch_add(1, Ordering::Relaxed);
    spec_dropped(unit, id, || format!("its take gave up: {} {} (slot #{})", TD_NAMES[td as usize], if td == TD_FRONT { PREFRONT_FAIL_NAMES[af as usize] } else { "" }, slot));
}

/// Stops the background compilers (speculative workers, O2/O3 tiers) so the owner thread is free
/// for a cache write while the app keeps running: an Android host about to be backgrounded, where
/// the process is killed rather than exited and the write must finish first.
pub fn stop_background_tiers() {
    DRAIN_ANYWAY.store(true, Ordering::SeqCst);
    SPEC_STOP.store(true, Ordering::SeqCst);
    crate::postframe::wake_image_window();
    TIER_STOP.store(true, Ordering::SeqCst);
    tier_wake_all();
}

/// The run summary's count of the speculative builds that ended without their code: the takes
/// that gave up, by reason, and the panics.
pub fn spec_drops_summary() -> String {
    let mut parts: Vec<String> = TD_NAMES.iter().zip(SPEC_TAKE_DROPS.iter()).map(|(name, n)| (name, n.load(Ordering::Relaxed))).filter(|(_, n)| *n > 0).map(|(name, n)| format!("take {name} {n}")).collect();
    let panics = SPEC_PANICS.load(Ordering::Relaxed);
    if panics > 0 {
        parts.push(format!("panics {panics}"));
    }
    parts.join(", ")
}

/// The process is ending on this thread: stops the background compilers (speculative workers,
/// O3, preemptible checks); from now on the owner serves only this thread's requests (and its
/// exit helper's): every other thread asking for a compile waits until the process is gone.
pub fn begin_exit() {
    begin_exit_for(owner::current_thread());
}

pub fn begin_exit_for(tid: u64) {
    crate::preempt::stop_all();
    owner::begin_exit_for(tid);
    SPEC_STOP.store(true, Ordering::SeqCst);
    crate::postframe::wake_image_window();
    TIER_STOP.store(true, Ordering::SeqCst);
    queue::wake();
    tier_wake_all();
}

/// Takes the pause turn (waits for a pause in progress to end). A thread inside a compile job
/// is not counted as running while it waits: the pause in progress may be waiting for it.
pub(super) fn take_pause_turn(mine: u32) {
    let me = me();
    if PAUSE_HOLDER.compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
        return;
    }
    if mine > 0 {
        job_rows::counted(false);
        BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
    let _budget = crate::pool::suspend();
    while PAUSE_HOLDER.compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
    if mine > 0 {
        BG_ACTIVE.fetch_add(1, Ordering::SeqCst);
        job_rows::counted(true);
    }
}

pub(crate) fn end_pause_turn() {
    PAUSE_HOLDER.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `insts` constants in one block (`insts + 1` counted instructions), or the same around a
    /// loop: a block that jumps into one branching back to itself.
    fn rir(name: &str, insts: usize, looping: bool) -> relax_backend::rir::Func {
        use relax_backend::rir::{Cls, Func, Inst, Term};
        let mut f = Func::new(name.to_string(), 0);
        let entry = f.block();
        let v = f.vreg(Cls::I);
        let mut body = vec![Inst::Iconst(v, 1)];
        for i in 1..insts {
            let w = f.vreg(Cls::I);
            body.push(Inst::Iconst(w, i as i64));
        }
        f.rets = vec![Cls::I];
        if looping {
            let (head, exit) = (f.block(), f.block());
            f.blocks[entry as usize].term = Term::Jump(head);
            f.blocks[head as usize].pos = vec![0; body.len()];
            f.blocks[head as usize].insts = body;
            f.blocks[head as usize].term = Term::Branch(v, head, exit);
            f.blocks[exit as usize].term = Term::Ret(vec![v]);
        } else {
            f.blocks[entry as usize].pos = vec![0; body.len()];
            f.blocks[entry as usize].insts = body;
            f.blocks[entry as usize].term = Term::Ret(vec![v]);
        }
        f
    }

    #[test]
    fn ahead_skips_small_non_looping_std_and_stops_2hop_std_fanout() {
        isolated_test!(ahead_skips_small_non_looping_std_and_stops_2hop_std_fanout);
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let dir = std::env::temp_dir().join(format!("relax-ahead-std-gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, "pub fn app(x: u64) -> u64 { x }\npub fn mid(x: u64) -> u64 { x }\npub fn small_app(x: u64) -> u64 { x }\n").unwrap();
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "ahead_std_gate", false).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        // (as a run does: the application's crate is the file's, not crate 0)
        crate::layout::set_root_crate(krate);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        // (a panic on the owner ends the process without its message: brought back here)
        let ran = crate::owner::call(crate::owner::Class::Program, || std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let u = &*up;
            assert!(u.cache.is_none(), "a cold run: no disk cache");
            let own = |name: &str| {
                let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name).unwrap();
                u.fn_id(FnKey::Inst(d, Vec::new()))
            };
            let std_fn = |name: &str| u.fn_id(FnKey::Inst(u.core_path(&["mem", name]).unwrap(), vec![u.tcx.tys.u64_]));
            let (app, mid, small_app) = (own("app"), own("mid"), own("small_app"));
            // core's: a small helper, what it calls, a looping fn, what an app fn calls, and two
            // straight-line fns either side of the bound
            let (helper, second, looping, via_app, below, at) = (std_fn("swap"), std_fn("replace"), std_fn("forget"), std_fn("take"), std_fn("size_of_val"), std_fn("align_of_val"));
            for id in [helper, second, looping, via_app, below, at] {
                assert_eq!((u.ahead_o3_is_std(id), u.ahead_o3_app(id), u.ahead_o3_never(id)), (true, false, false), "{}: a fn of core that the mode builds", u.fns[id as usize].name);
            }
            for id in [app, mid, small_app] {
                assert!(!u.ahead_o3_is_std(id), "{}: the application's", u.fns[id as usize].name);
            }
            // each has its first code (a speculative worker's, waiting for a call) and its RIR
            let give = |id: u32, body: relax_backend::rir::Func, calls: &[u32]| {
                let f = &mut (&mut *up).fns[id as usize];
                f.rir = Some(std::sync::Arc::new(body));
                f.rir_refs = calls.into();
                f.spec = Some(Box::new(SpecCode { code: Vec::new(), map: Vec::new(), relocs: Vec::new(), record: true, digest: None, baseline: false, held: None, deferred: None }));
            };
            give(app, rir("app", 9, false), &[helper, looping, mid]);
            give(mid, rir("mid", 9, false), &[via_app]);
            give(small_app, rir("small_app", 9, false), &[]);
            give(helper, rir("helper", 9, false), &[second]);
            give(second, rir("second", 9, false), &[]);
            give(looping, rir("looping", 39, true), &[]);
            give(via_app, rir("via_app", 9, false), &[]);
            give(below, rir("below", AHEAD_O3_STD_MIN_INSTS - 2, false), &[]);
            give(at, rir("at", AHEAD_O3_STD_MIN_INSTS - 1, false), &[]);
            let count = |id: u32| relax_codegen::opt::inst_count(u.fns[id as usize].rir.as_ref().unwrap());
            assert_eq!((count(helper), count(below), count(at)), (10, AHEAD_O3_STD_MIN_INSTS - 1, AHEAD_O3_STD_MIN_INSTS));
            assert!(count(looping) >= 40 && ahead_o3_loops(u.fns[looping as usize].rir.as_ref().unwrap()) && !ahead_o3_loops(u.fns[helper as usize].rir.as_ref().unwrap()));
            // `app` ran: its callees and theirs are candidates, but not what a std callee calls
            (&mut *up).fns[app as usize].compiled = true;
            let (queued, seen) = with_ahead_o3(up, |a| {
                while u.ahead_o3_scan(a) {}
                (a.queues[0].iter().copied().collect::<Vec<u32>>(), a.seen.clone())
            });
            for id in [helper, looping, mid] {
                assert!(queued.contains(&id), "{}: called by code that ran", u.fns[id as usize].name);
            }
            assert!(queued.contains(&via_app), "two calls away through an application fn: queued");
            assert!(!queued.contains(&second) && !seen.contains(&second), "two calls away through a fn of core: not queued");
            // the stand-ins: none for a small straight-line fn of std
            assert_eq!(ahead_o3_step(up, helper, 0), AheadStep::Skip, "a 10-instruction fn of core without a loop gets no stand-in");
            assert_eq!(ahead_o3_step(up, below, 0), AheadStep::Skip, "one instruction under the bound");
            assert_eq!(ahead_o3_step(up, at, 0), AheadStep::Build, "at the bound");
            assert_eq!(ahead_o3_step(up, looping, 0), AheadStep::Build, "a fn of core with a loop gets its stand-in");
            assert_eq!(ahead_o3_step(up, small_app, 0), AheadStep::Build, "the application's small fn gets its stand-in as before");
        })).map_err(|e| e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()));
        assert_eq!(ran, Ok(()));
        std::mem::forget(u);
    }
}
