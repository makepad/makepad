//! Keeps the program heaps up, and names the code app-main runs when it stops finishing UI turns.
//!
//! The thread starts with the boot ([`start_upkeep`]) and gives the heaps their once-a-second pass,
//! which `makepad run`'s monitor does elsewhere. Every app of the machine shares this process, so
//! it goes on without an app-main to watch, and while one waits.
//!
//! Once a watched app-main has finished a turn, the thread looks once a second while app-main runs,
//! and ever more rarely, down to once per `PARKED_NS`, while it waits for input. When no turn has
//! finished for `STALL_NS` and app-main kept a core busy meanwhile (a spin, not an idle wait), it
//! samples app-main's registers with a real-time signal, walks its frame records and
//! logs the frames as the JIT names them: once per stall. A supervised desktop is watched by the
//! frames its session presents ([`watch_session`]), and its supervisor hears of a stall that lasts.

use crate::{perf_telemetry, KernelPalTable};
use makepad_os_core::abi::PalThreadStat;
use relax_compiler::{jit, zone_alloc};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, Once};
use std::time::Duration;

const STALL_NS: u64 = 5_000_000_000;
/// A desktop this long in one turn is stuck for good.
const STUCK_NS: u64 = 30_000_000_000;
/// The share of the time between two looks app-main must have run to count as stuck, not waiting.
const BUSY_PERCENT: u64 = 70;
/// Under this share app-main waits for input: the looks move apart.
const PARKED_PERCENT: u64 = 1;
const LOOK_NS: u64 = 1_000_000_000;
const PARKED_NS: u64 = 64 * LOOK_NS;
const DEPTH: usize = 24;
/// Offsets in std_shim's glibc-layout `ucontext_t`: AArch64's x29, sp and pc of `uc_mcontext`,
/// x86-64's rbp, rsp and rip of its `gregs`.
#[cfg(target_arch = "aarch64")]
const UC_REGS: [usize; 3] = [176 + 8 + 29 * 8, 432, 440];
#[cfg(target_arch = "x86_64")]
const UC_REGS: [usize; 3] = [40 + 10 * 8, 40 + 15 * 8, 40 + 16 * 8];

/// glibc's `struct sigaction`, as std_shim takes it.
#[repr(C)]
struct SigAction {
    handler: usize,
    mask: [u64; 16],
    flags: i32,
    pad: i32,
    restorer: usize,
}

const SA_SIGINFO: i32 = 4;

extern "C" {
    fn sigaction(signal: i32, new: *const SigAction, old: *mut SigAction) -> i32;
    fn pthread_kill(thread: u64, signal: i32) -> i32;
    fn pthread_self() -> u64;
    fn __libc_current_sigrtmin() -> i32;
    fn __libc_current_sigrtmax() -> i32;
}

#[derive(Clone, Copy)]
struct AppMain {
    tid: u64,
    /// Just below app-main's first frame: frame records end there.
    stack_top: u64,
    signal: i32,
    session: Option<Session>,
}

/// The session whose presented frames are app-main's turns, and who hears that it is stuck.
#[derive(Clone, Copy)]
struct Session { id: u32, stuck: fn(u32, Duration) }

impl AppMain {
    fn turns(&self) -> u64 {
        match self.session {
            Some(session) => makepad_hal::Hal::global().session_view(session.id).map_or(0, |s| s.presented_frame()),
            None => perf_telemetry::ui_turns_done(),
        }
    }

    fn looks(&self, now: u64) -> Looks {
        let limits: &[u64] = if self.session.is_some() { &[STALL_NS, STUCK_NS] } else { &[STALL_NS] };
        Looks::new(self.turns(), now, limits)
    }
}

/// The app-main to watch: a restarted app's replaces the one before.
static APP_MAIN: Mutex<Option<AppMain>> = Mutex::new(None);
/// An app-main came, or another took over.
static REPLACED: Condvar = Condvar::new();

fn app_main() -> std::sync::MutexGuard<'static, Option<AppMain>> { APP_MAIN.lock().unwrap_or_else(|e| e.into_inner()) }
static SAMPLE: [AtomicU64; DEPTH] = [const { AtomicU64::new(0) }; DEPTH];
static SAMPLE_LEN: AtomicUsize = AtomicUsize::new(0);
static STACK_TOP: AtomicU64 = AtomicU64::new(0);

/// Starts the thread, once per boot and on every board, whatever is launched and however.
pub fn start_upkeep(pal: &'static KernelPalTable) {
    static START: Once = Once::new();
    START.call_once(|| {
        let spawned = std::thread::Builder::new().name("ui-watchdog".into()).stack_size(256 << 10).spawn(move || watch(pal));
        if let Err(e) = spawned {
            eprintln!("[ui-watchdog] not started: {e}");
        }
    });
}

/// Called first thing on app-main, where the GPU backend counts UI turns: claims the highest free
/// real-time signal for samples and has the thread watch this one; the app-main of a restarted app
/// takes over both. Without a free signal there is no watch.
pub fn watch_this_thread() { watch_main(None); }

/// Watches the calling thread, a desktop's app-main, on any board. Not every board's GPU backend
/// counts UI turns: a frame `session` presents is one here. `stuck` hears how long the thread has
/// kept a core busy without one, once that is long enough to give it up.
pub fn watch_session(session: u32, stuck: fn(u32, Duration)) {
    watch_main(Some(Session { id: session, stuck }));
}

fn watch_main(session: Option<Session>) {
    let marker = 0u8;
    let stack_top = &marker as *const u8 as u64;
    // SAFETY: plain C calls into std_shim; `old` and `new` live across them.
    let signal = app_main().map(|app| app.signal).or_else(|| unsafe {
        let mut old = SigAction { handler: 0, mask: [0; 16], flags: 0, pad: 0, restorer: 0 };
        let new = SigAction { handler: on_sample as *const () as usize, mask: [0; 16], flags: SA_SIGINFO, pad: 0, restorer: 0 };
        (__libc_current_sigrtmin()..=__libc_current_sigrtmax()).rev()
            .find(|&s| sigaction(s, std::ptr::null(), &mut old) == 0 && old.handler == 0 && sigaction(s, &new, std::ptr::null_mut()) == 0)
    });
    let Some(signal) = signal else {
        eprintln!("[ui-watchdog] no free real-time signal: app-main stalls go unnamed");
        return;
    };
    STACK_TOP.store(stack_top, Ordering::Release);
    // SAFETY: a plain C call.
    let tid = unsafe { pthread_self() };
    *app_main() = Some(AppMain { tid, stack_top, signal, session });
    REPLACED.notify_all();
}

/// Runs on app-main, inside std_shim's signal delivery: atomics and reads of its own stack only.
extern "C" fn on_sample(_signal: i32, _info: *mut u8, context: *mut u8) {
    // SAFETY: `context` is the ucontext std_shim built for this delivery.
    let [mut fp, sp, pc] = UC_REGS.map(|at| unsafe { (context.add(at) as *const u64).read() });
    let top = STACK_TOP.load(Ordering::Acquire);
    SAMPLE[0].store(pc, Ordering::Relaxed);
    let mut n = 1;
    while n < DEPTH && fp >= sp && fp % 8 == 0 && fp.saturating_add(16) <= top {
        // SAFETY: `[fp, fp + 16)` lies between the sampled sp and the stack's top: live stack.
        let (next, ret) = unsafe { ((fp as *const u64).read(), ((fp + 8) as *const u64).read()) };
        if ret == 0 || next <= fp {
            break;
        }
        SAMPLE[n].store(ret, Ordering::Relaxed);
        n += 1;
        fp = next;
    }
    SAMPLE_LEN.store(n, Ordering::Release);
}

fn cpu_ns(pal: &'static KernelPalTable, tid: u64) -> Option<u64> {
    if pal.version < 16 { return None; }
    let mut threads = vec![PalThreadStat::default(); 128];
    let total = loop {
        let total = (pal.thread_list_stats)(threads.as_mut_ptr(), threads.len());
        if total <= threads.len() { break total; }
        // (more may start meanwhile)
        threads.resize(total + 16, PalThreadStat::default());
    };
    threads.truncate(total);
    threads.iter().find(|t| t.tid == tid).map(|t| t.cpu_ns)
}

/// What the looks at one app-main have shown, and when the next one is due.
struct Looks {
    turns: u64,
    /// When app-main last finished a turn or left the core to others: it has kept one busy since.
    since: u64,
    /// The time of the last look without a new turn, and app-main's CPU time then.
    cpu: Option<(u64, u64)>,
    /// The stalls worth a word, and how many of them this one has had.
    limits: &'static [u64],
    told: usize,
    /// From this look to the next.
    every: u64,
}

impl Looks {
    fn new(turns: u64, now: u64, limits: &'static [u64]) -> Self {
        Self { turns, since: now, cpu: None, limits, told: 0, every: LOOK_NS }
    }

    /// One look. Answers how long app-main has been stuck, once per limit a stall passes.
    fn look(&mut self, turns: u64, now: u64, cpu: impl FnOnce() -> Option<u64>) -> Option<u64> {
        if turns != self.turns {
            *self = Self::new(turns, now, self.limits);
            return None;
        }
        // An ended app-main has no CPU time, until a restart brings the next.
        let limit = self.limits.get(self.told).filter(|_| turns != 0).copied();
        let Some((limit, ran)) = limit.zip(limit.and_then(|_| cpu())) else {
            self.every = (self.every * 2).min(PARKED_NS);
            return None;
        };
        let (at, before) = self.cpu.replace((now, ran))?;
        let (ran, span) = (ran.saturating_sub(before).saturating_mul(100), now.saturating_sub(at));
        self.every = if ran < PARKED_PERCENT * span { (self.every * 2).min(PARKED_NS) } else { LOOK_NS };
        if ran < BUSY_PERCENT * span {
            self.since = now;
            return None;
        }
        let stalled = now.saturating_sub(self.since);
        if stalled < limit { return None; }
        self.told += self.limits[self.told..].iter().take_while(|&&limit| stalled >= limit).count();
        Some(stalled)
    }
}

/// The heaps' upkeep, due once a second.
struct Upkeep {
    due: u64,
    /// The functions compiled when the compile scratch was last given back.
    compiled: u64,
}

impl Upkeep {
    const EVERY_NS: u64 = 1_000_000_000;
    /// Huge-page collapses per heap and pass (Linux), as in `makepad run`.
    const COLLAPSES: usize = 64;

    fn new(now: u64) -> Self { Self { due: now + Self::EVERY_NS, compiled: 0 } }

    /// Whether a pass is due, and whether something was compiled since the last: only that
    /// leaves scratch to give back.
    fn tick(&mut self, now: u64, compiled: u64) -> Option<bool> {
        if now < self.due { return None; }
        self.due = now + Self::EVERY_NS;
        Some(std::mem::replace(&mut self.compiled, compiled) != compiled)
    }

    fn run(&mut self, now: u64) {
        let compiled = jit::COMPILED_FNS.load(Ordering::Relaxed) + jit::TIER1_INSTALLS.load(Ordering::Relaxed);
        let Some(scratch) = self.tick(now, compiled) else { return };
        // Starts the next trim epoch: each thread takes back what others freed of its blocks, and
        // this one does it for the threads that wait.
        zone_alloc::domain::densify_all(Self::COLLAPSES);
        if scratch {
            zone_alloc::burst_trim();
            zone_alloc::slots_trim();
        }
    }
}

/// What the thread does: the heaps' upkeep always, and looks at app-main once there is one.
struct Watch {
    upkeep: Upkeep,
    main: Option<Watched>,
}

/// The app-main under watch, and when the next look at it is due.
struct Watched { app: AppMain, looks: Looks, look_at: u64 }

impl Watched {
    fn new(app: AppMain, now: u64) -> Self {
        let looks = app.looks(now);
        Self { app, look_at: now + looks.every, looks }
    }
}

impl Watch {
    fn new(now: u64) -> Self { Self { upkeep: Upkeep::new(now), main: None } }

    /// Waits until something is due or another app-main comes, and takes the look that is due.
    /// Answers an app-main that is stuck, and for how long.
    fn wait(&mut self, now: impl Fn() -> u64, cpu_ns: impl Fn(u64) -> Option<u64>) -> Option<(AppMain, u64)> {
        let due = self.main.as_ref().map_or(self.upkeep.due, |main| main.look_at.min(self.upkeep.due));
        let watched = self.main.as_ref().map(|main| main.app.tid);
        let same = |latest: &mut Option<AppMain>| latest.is_none_or(|latest| Some(latest.tid) == watched);
        let wait = Duration::from_nanos(due.saturating_sub(now()));
        let latest = *REPLACED.wait_timeout_while(app_main(), wait, same).unwrap_or_else(|e| e.into_inner()).0;
        if let Some(latest) = latest.filter(|latest| Some(latest.tid) != watched) {
            self.main = Some(Watched::new(latest, now()));
            return None;
        }
        let main = self.main.as_mut().filter(|main| now() >= main.look_at)?;
        let stalled = main.looks.look(main.app.turns(), now(), || cpu_ns(main.app.tid));
        main.look_at = now() + main.looks.every;
        stalled.map(|stalled| (main.app, stalled))
    }
}

fn watch(pal: &'static KernelPalTable) {
    let now = || (pal.monotonic_ns)();
    let mut watch = Watch::new(now());
    loop {
        if let Some((app, stalled)) = watch.wait(now, |tid| cpu_ns(pal, tid)) {
            report(&app, stalled);
            if let Some(session) = app.session.filter(|_| stalled >= STUCK_NS) { (session.stuck)(session.id, Duration::from_nanos(stalled)); }
        }
        watch.upkeep.run(now());
    }
}

fn report(app: &AppMain, stalled_ns: u64) {
    SAMPLE_LEN.store(0, Ordering::Release);
    // SAFETY: a plain C call; std_shim delivers the signal at app-main's next interrupt.
    let rc = unsafe { pthread_kill(app.tid, app.signal) };
    let mut n = 0;
    for _ in 0..50 {
        n = SAMPLE_LEN.load(Ordering::Acquire);
        if rc != 0 || n != 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let secs = stalled_ns as f64 / 1e9;
    if n == 0 {
        eprintln!("[ui-hang] app-main finished no UI turn for {secs:.1} s while busy; its registers could not be sampled (rc {rc})");
        return;
    }
    let pcs: Vec<u64> = SAMPLE[..n].iter().map(|pc| pc.load(Ordering::Relaxed)).collect();
    let mut partial = Vec::new();
    let frames = relax_compiler::inspect::symbolise_within(&[pcs], &mut partial, 500);
    let mut text = format!("[ui-hang] app-main finished no UI turn for {secs:.1} s while busy (stack top {:#x}); it runs:", app.stack_top);
    for (i, f) in frames.iter().flatten().enumerate() {
        let slot = f.slot.map(|s| format!(" slot {s}")).unwrap_or_default();
        text.push_str(&format!("\n  #{i} {:#x} {} {}{slot} [{}]", f.pc, f.name, f.at, f.module));
    }
    for p in partial {
        text.push_str(&format!("\n  ({p})"));
    }
    eprintln!("{text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Looks until `end`, app-main running `percent` of the time: the looks taken and the stalls.
    fn run(looks: &mut Looks, now: &mut u64, cpu: &mut u64, end: u64, percent: u64) -> (u32, Vec<u64>) {
        let (mut count, mut stalls) = (0, Vec::new());
        while *now < end {
            *cpu += looks.every / 100 * percent;
            *now += looks.every;
            count += 1;
            stalls.extend(looks.look(9, *now, || Some(*cpu)));
        }
        (count, stalls)
    }

    #[test]
    fn a_parked_ui_is_left_alone_and_a_stuck_one_named_once() {
        let s = LOOK_NS;
        let (mut looks, mut now, mut cpu) = (Looks::new(9, 0, &[STALL_NS]), 0, 0);
        let (count, stalls) = run(&mut looks, &mut now, &mut cpu, 3600 * s, 0);
        assert_eq!((looks.every, stalls.len()), (PARKED_NS, 0));
        assert!(count < 65, "an hour without input took {count} looks");
        // Stuck in the turn the next input starts: the first look sees it.
        let (_, stalls) = run(&mut looks, &mut now, &mut cpu, 3800 * s, 100);
        assert_eq!(stalls, [PARKED_NS]);

        // Stuck right after a turn, and named again only after another.
        for _ in 0..2 {
            looks.turns = 8;
            assert_eq!(looks.look(9, now, || Some(cpu)), None);
            let end = now + 600 * s;
            assert_eq!(run(&mut looks, &mut now, &mut cpu, end, 100).1, [STALL_NS]);
        }
        // Busy, but not stuck.
        let (mut looks, mut now, mut cpu) = (Looks::new(9, 0, &[STALL_NS]), 0, 0);
        assert_eq!(run(&mut looks, &mut now, &mut cpu, 60 * s, 30), (60, vec![]));
        // A desktop's is named, and given up when it lasts.
        let (mut looks, mut now, mut cpu) = (Looks::new(9, 0, &[STALL_NS, STUCK_NS]), 0, 0);
        assert_eq!(run(&mut looks, &mut now, &mut cpu, 60 * s, 100).1, [STALL_NS, STUCK_NS]);
    }

    #[test]
    fn heaps_are_kept_up_once_a_second_and_scratch_only_after_compiles() {
        let s = Upkeep::EVERY_NS;
        let mut upkeep = Upkeep::new(0);
        assert_eq!(upkeep.tick(s - 1, 5), None);
        assert_eq!([upkeep.tick(s, 5), upkeep.tick(s + 1, 6), upkeep.tick(2 * s, 6), upkeep.tick(3 * s, 6)],
            [Some(true), None, Some(true), Some(false)]);
        // A late pass is one pass, not the missed ones.
        assert_eq!([upkeep.tick(9 * s, 6), upkeep.tick(9 * s + 1, 6)], [Some(false), None]);
        let passes = (0..600).filter(|n| upkeep.tick(10 * s + n * s / 10, 6).is_some()).count();
        assert_eq!(passes, 60);
    }

    /// A cold boot, a board without UI turns and a boot without a free signal watch no app-main.
    #[test]
    fn upkeep_goes_on_before_and_after_an_app_main_comes() {
        // Every reading is a second later: something is always due, and nothing sleeps.
        let clock = std::cell::Cell::new(0);
        let now = || { clock.set(clock.get() + LOOK_NS); clock.get() };
        let mut watch = Watch::new(0);
        let minute = |watch: &mut Watch| for turn in 0..60 {
            assert!(watch.wait(now, |_| None).is_none());
            assert!(watch.upkeep.tick(now(), 0).is_some(), "no pass in turn {turn}");
        };
        assert!(app_main().is_none());
        minute(&mut watch);
        assert!(watch.main.is_none());
        *app_main() = Some(AppMain { tid: 7, stack_top: 0, signal: 0, session: None });
        minute(&mut watch);
        *app_main() = None;
        assert_eq!(watch.main.map(|main| main.app.tid), Some(7), "it is watched as soon as it is there");
    }

    /// Time spent idle or at light work is no part of a stall: only busy looks in a row are.
    #[test]
    fn work_after_an_idle_minute_is_no_stall() {
        let s = LOOK_NS;
        let (mut looks, mut now, mut cpu) = (Looks::new(9, 0, &[STALL_NS, STUCK_NS]), 0, 0);
        run(&mut looks, &mut now, &mut cpu, 200 * s, 0);
        assert_eq!(looks.every, PARKED_NS);
        // An idle minute that ends in a second of work, 1.5 % of the look, then two busy seconds.
        (now, cpu) = (now + PARKED_NS, cpu + s);
        assert_eq!(looks.look(9, now, || Some(cpu)), None);
        let end = now + 2 * s;
        assert_eq!(run(&mut looks, &mut now, &mut cpu, end, 100), (2, vec![]));
        // One look with the core free, and the count starts over.
        let end = now + s;
        assert_eq!(run(&mut looks, &mut now, &mut cpu, end, 50).1, []);
        let end = now + STUCK_NS - s;
        assert_eq!(run(&mut looks, &mut now, &mut cpu, end, 100).1, [STALL_NS]);
        let end = now + s;
        assert_eq!(run(&mut looks, &mut now, &mut cpu, end, 100).1, [STUCK_NS]);
    }
}
