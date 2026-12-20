//! The owner thread: the one thread that runs every
//! step reading or changing a unit's mutable state -- lazy compiles' fronts and installs, constant
//! and static evaluation (and the JIT code they run), the disk cache, patches, tier installs, the
//! exit summary. There is no unit lock. Other threads hand it closures and wait for them
//! (`call`); it never blocks on another thread: every wait on it is a pump (`pump_wait`) that
//! serves the requests which may be what it waits for.
//!
//! Every request runs in a fresh frame (jit::frame_enter) and in its requester's query context
//! (relax_base::query): queries it runs record their reads where the requester's would, and a
//! query the requester is running is the parent of the ones the request starts, so a real cycle
//! through a request is the query engine's cycle error. A request served nested inside an
//! earlier request's wait that reaches something only that earlier request can finish (a query
//! or a build it has open, a load, a constant it is evaluating) is cancelled (`OwnerBusy`) and
//! its requester posts it again.

use std::any::Any;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use relax_session::sync::{Condvar, Mutex};

/// Request classes (service order: SERVICE_ORDER).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Class {
    /// asked by a pure job that may hold what the owner waits for (a constant's value for a type
    /// check, a report): served also inside every pump
    Job = 0,
    /// a bounded, guarded step (OWNERARCH.DESIGN.md rule I-PUB, `publish`): a back end's finish,
    /// background bookkeeping, the take of a background build. It runs
    /// no front, no initializer, no JIT code, no wait and no request, so it is never refused and is
    /// served inside every pump. Served after the program's requests, except that a program request
    /// the owner posted to itself (the next step of its own work, a real-time reach's) waits behind
    /// the publishes queued when it was posted (`Req::own_ahead`). So a program thread waits for the
    /// one publish running when it asks, plus those counted ahead of an owner step queued before
    /// it; the main thread is exempt (main's requests go first). A publish in turn may wait for one
    /// such step, and a step is not held to its budget: one compile can overrun it, and the step
    /// that completes a reach also runs the reach's tail, up to about 3 s in all (11-18)
    Publish = 1,
    /// the program's threads (its main thread among them, in one FIFO: OWNERARCH.DESIGN.md step 6),
    /// patches, structural steps (loads, adopts), inspect
    Program = 2,
    /// Speculative work. Never serves a dependency inside an owner pump.
    Background = 3,
}
pub const CLASSES: usize = 4;
const CLASS_OF: [Class; CLASSES] = [Class::Job, Class::Publish, Class::Program, Class::Background];
const SERVICE_ORDER: [usize; CLASSES] = [Class::Job as usize, Class::Program as usize, Class::Publish as usize, Class::Background as usize];
pub const CLASS_NAMES: [&str; CLASSES] = ["job", "publish", "program", "background"];
/// makepad inspect's timeline span names of the owner's service, by class
const SERVE_NAMES: [&str; CLASSES] = ["serve job", "serve publish", "serve program", "serve background"];

impl Class {
    /// a publish: never refused, served inside pumps
    pub fn is_finish(self) -> bool {
        self == Class::Publish
    }

    /// The requester stays a running compile job while it waits (it holds front guards, queries,
    /// or slots in flight that only its finish releases). An allocator swap or fork waits for
    /// every running job, so these are the classes the owner serves for any thread while the jobs
    /// are paused: one predicate for both sides, so a swap never waits for a job whose request
    /// the pause holds back (an O2/speculation/O3 finish queued as a background finish during a
    /// CEF-load swap hung an app: "jobs active 1").
    pub fn keeps_job(self) -> bool {
        self == Class::Job || self.is_finish()
    }
}

const QUEUED: u8 = 0;
const RUNNING: u8 = 1;
const DONE: u8 = 2;
/// the owner touches the request no more: the requester may return (and free it)
const RELEASED: u8 = 3;
/// Spin budgets, in microseconds of `spin_loop` iterations. The loops count iterations and read no
/// clock: a clock read per iteration was a tenth of a cold start's cycles. The iteration cost is
/// measured once (`calibrate`, on the owner thread at start), so a budget keeps its length on any
/// core. A sleep/wake pair costs tens of microseconds; warm launches make thousands of short
/// requests in a row. A requester spins only when the owner is free to take its request at once
/// (not asleep, not serving another request, nothing else queued): then the answer of a short
/// request comes within the budget. Behind a long request it sleeps straight away.
///
/// Wakeup protocol (the spin is only an optimisation in front of it, never part of it):
/// - the requester sleeps on `req.done`: it checks `*done` under that mutex before each wait, and
///   the owner sets `*done` and notifies under the same mutex, so a completion between the check
///   and the wait is seen;
/// - the owner sleeps on `WAKE` only with `Q` held and `OWNER_ASLEEP` set, after finding the lanes
///   empty under `Q`; `push` adds under `Q` and then reads `OWNER_ASLEEP` (SeqCst), so a request
///   posted between the owner's check and its wait is either seen by the check or notifies.
/// - the owner takes `ROLE` before checking the pause in `pick` and releases it on an empty
///   pick before sleeping, so a pauser can drain even with held-back requests queued.
const REQUESTER_SPIN_US: u32 = 60;
const OWNER_SPIN_US: u32 = 60;
/// The owner's spin after a request of the main thread: a lazy compile on the UI thread asks again
/// once its back end has built a fn (a large app's first drag on a cold start: 60-140 UI round trips
/// in a frame, each paying the owner's futex wake, 0.15-0.3 ms on a busy box)
const OWNER_MAIN_SPIN_US: u32 = 1000;
/// spin iterations per microsecond (0: not measured yet, nobody spins)
static SPIN_PER_US: AtomicU32 = AtomicU32::new(0);

fn calibrate() {
    // When the requester and owner share one CPU, spinning delays the
    // thread whose progress ends the wait.
    if makepad_cpu_budget::machine_cores() == 1 { return; }
    static PROBE: AtomicU32 = AtomicU32::new(0);
    const N: u32 = 4000;
    let mut best = u128::MAX;
    for _ in 0..3 {
        let t0 = std::time::Instant::now();
        for _ in 0..N {
            if PROBE.load(Ordering::Relaxed) != 0 {
                break;
            }
            std::hint::spin_loop();
        }
        best = best.min(t0.elapsed().as_nanos());
    }
    SPIN_PER_US.store(((N as u128 * 1000 / best.max(1)) as u32).clamp(1, 100_000), Ordering::Relaxed);
}

fn spin_iters(us: u32) -> u32 {
    SPIN_PER_US.load(Ordering::Relaxed).saturating_mul(us)
}

struct Req {
    run: *mut dyn FnMut(),
    class: Class,
    /// where it was asked (postframe's long-request log)
    site: &'static std::panic::Location<'static>,
    /// requester (os thread id)
    from: u64,
    /// Captured on the requester. A domain can stop while this request is queued.
    ui: bool,
    /// One structural step of a loader. Never run in a pump.
    loader: bool,
    /// Number of requests that can still pass this background step.
    passes: Cell<Option<usize>>,
    /// Asked by background work: the I-PURE census counts what it runs (`pure_note`).
    bg: bool,
    /// the requester's query context
    ctx: *const (),
    /// the requester's compile record (jit::main_rec)
    rec: *const (),
    job: Option<std::sync::Arc<crate::pool::JobClass>>,
    state: AtomicU8,
    panic: Cell<Option<Box<dyn Any + Send>>>,
    /// where it panicked on the owner (lifeline's record there): the requester's own record when
    /// it resumes the panic, so a caught compiler panic names its position (lifeline::panic_line)
    panic_at: Cell<crate::lifeline::PanicAt>,
    /// false: posted (heap, nobody waits); the owner frees it
    waited: bool,
    /// asked only of a free owner (`call_within` 0: the abort reporter's warm-up): withdrawn rather
    /// than waited for, so long work does not give way for it (request_waiting)
    probe: bool,
    /// a program thread's lazy compile front (`call_or_yield`): served outermost, it gives the owner
    /// back rather than wait for a build another thread runs while program requests queue
    yields: bool,
    /// it did (`yield_for_build`): the build it waits for off the owner
    yielded: Cell<Option<crate::jit::Yielded>>,
    /// the class of the requester: a job it waits for runs at that (`waiter_class`)
    waiter_class: u8,
    /// the requester holds a front read (a background check asking for a constant): a front
    /// write made for this request would wait for that read (`serving_reader`)
    reader: bool,
    /// main-thread request accounting (0: not a main-thread request): wall ns at the push, and at
    /// the owner's completion
    t_push: u64,
    /// a main-thread program or publish request after the first present: wall ns at the push (0:
    /// another): what it queued behind is charged to that request's site (`owner` answer)
    t_main: u64,
    t_serve: AtomicU64,
    t_done: AtomicU64,
    /// a program request the owner posted to itself (post_queued on the owner: the next step of
    /// its own work, a real-time reach's): the publishes queued when it was posted, which pick
    /// serves before it. Program requests go before publishes (SERVICE_ORDER), so a walk that
    /// posts its next step after every step kept the publish lane waiting for the walk's whole
    /// length: a cold test binary's compile workers and test threads waited 76 s for their
    /// publishes behind a 190k-slot reach, and two tests ran out of their own deadlines (11-18)
    own_ahead: Cell<u32>,
    /// the requester sleeps on these until Done (no thread handle: a thread's TLS destructors
    /// compile too, after std::thread::current() is gone)
    done: Mutex<bool>,
    wake: Condvar,
}

struct Queue {
    lanes: [VecDeque<usize>; CLASSES],
    /// posted tasks go unrun (`void_posts`): read as the owner picks each request
    void: bool,
}

static Q: Mutex<Queue> = Mutex::new(Queue { lanes: [const { VecDeque::new() }; CLASSES], void: false });

static WAKE: Condvar = Condvar::new();
static STARTED: std::sync::Once = std::sync::Once::new();
/// The owner thread ends when no request is left (`stop`).
static STOP: AtomicBool = AtomicBool::new(false);
static OWNER_JOIN: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);
/// Foreground Program requests queued. A demand front never gives way to a loader.
static FOREGROUND: AtomicU32 = AtomicU32::new(0);
/// All queued work ahead of the Background lane, including posts and loaders.
static PRIORITY_QUEUED: AtomicU32 = AtomicU32::new(0);
/// queued requests of the main thread and interactive domains
static MAIN_QUEUED: AtomicU32 = AtomicU32::new(0);
/// those threads' queued publishes (their lazy compiles' finishes): served first (pick)
static MAIN_PUBLISH: AtomicU32 = AtomicU32::new(0);
/// Job requests queued that a thread waits for (not posted ones, nor probes of a free owner): long
/// work stops for them too (request_waiting)
static JOBS_WAITING: AtomicU32 = AtomicU32::new(0);
/// requests queued (any class): the idle owner spins on it
static QUEUED_N: AtomicU32 = AtomicU32::new(0);
/// Only the owner waits on WAKE, either in its outer loop or a nested pump.
static OWNER_ASLEEP: AtomicBool = AtomicBool::new(false);
/// the owner is inside `serve` (a heuristic only: the requesters' spin budget reads it)
static OWNER_SERVING: AtomicBool = AtomicBool::new(false);

/// os thread id of the owner thread
static OWNER_TID: AtomicU64 = AtomicU64::new(0);
/// The owner holds its thread id here from before pick through its drains, and across a fork
/// park. An empty pick or the end of that work frees it. Dekker pair: the owner stores ROLE
/// then reads BG_PAUSE in pick, the pauser stores BG_PAUSE then reads ROLE. All four are
/// SeqCst, so one sees the other while both claims stand.
static ROLE: AtomicU64 = AtomicU64::new(0);
struct RoleGuard;
impl Drop for RoleGuard {
    fn drop(&mut self) {
        ROLE.store(0, Ordering::SeqCst);
    }
}
static OWNER_THREAD: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();
/// the threads ending the process (0: none): from then on only their requests (and Job / Finish
/// ones) are served -- other threads' requests wait until the process is gone
static EXIT_TID: AtomicU64 = AtomicU64::new(0);
static EXIT_HELPER: AtomicU64 = AtomicU64::new(0);
/// a forked child: one thread, which runs every request itself
static CHILD: AtomicBool = AtomicBool::new(false);
/// wall ns the owner spent serving, by class (the run summary)
pub static BUSY_NS: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
/// The main thread's requests to the owner (run summary): [count, wait ns, queue delay ns (push ->
/// served), wake delay ns (owner done -> requester running), then count and wait ns of the waits
/// below 20 us, 200 us, 2 ms and above]
pub static MAIN_ACC: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
/// the main thread's longest wait for a request after the first present (ns), and the class and
/// requester the owner was serving when it began (a frame hitch: run summary)
pub static MAIN_WAIT_MAX: AtomicU64 = AtomicU64::new(0);
static MAIN_WAIT_BEHIND: AtomicU64 = AtomicU64::new(u64::MAX);
/// The owner's own work between requests now (0: none; 1 the real-time vtables, 2 the constants
/// background fronts asked for, 3 the left-out O3 builds): what main's request queued behind when
/// the owner served no request (RELAX_MAIN_COMPILE_LOG)
static OWN_NOW: AtomicU8 = AtomicU8::new(0);
/// what the owner serves now: class (u8::MAX: idle) and requester
static NOW_CLASS: AtomicU8 = AtomicU8::new(u8::MAX);
static NOW_FROM: AtomicU64 = AtomicU64::new(0);
/// the call site of the request being served (null: none)
static NOW_SITE: std::sync::atomic::AtomicPtr<std::panic::Location<'static>> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// (owner) the line of the request being served (0: none)
pub fn serving_line() -> u32 {
    let p = NOW_SITE.load(Ordering::Relaxed);
    if p.is_null() { 0 } else { unsafe { (*p).line() } }
}
/// when the request being served began (wall ns; 0: idle)
static NOW_T0: AtomicU64 = AtomicU64::new(0);

// ------------------------------------------------------------ owner time by request site (diagnostics)

/// Owner time by request site (run summary `owner by site`): what each call site cost the owner,
/// how much of it was O1 optimisation (optimize_rir on the owner), and how long the main thread's
/// requests queued behind it after the first present. One lock-free table: a site is entered by a
/// CAS on an empty row; a full table counts the rest in its last row.
pub struct SiteAcc {
    site: std::sync::atomic::AtomicPtr<std::panic::Location<'static>>,
    class: AtomicU8,
    /// [requests, owner ns, O1 optimisation ns on the owner, main's queue ns behind it, main waits behind it,
    /// services of 1 ms or more, the longest service ns, the services by length (HOLD_EDGES_US), then
    /// the ns its services spent in owner waits (`pump_wait`: waiting, and serving what they let in)]
    pub acc: [AtomicU64; SITE_FIELDS],
}

const SITES_N: usize = 96;
pub static SITES: [SiteAcc; SITES_N] = [const { SiteAcc { site: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()), class: AtomicU8::new(0), acc: [const { AtomicU64::new(0) }; SITE_FIELDS] } }; SITES_N];
pub const SITE_REQS: usize = 0;
pub const SITE_NS: usize = 1;
pub const SITE_OPT_NS: usize = 2;
pub const SITE_BEHIND_NS: usize = 3;
pub const SITE_BEHIND_N: usize = 4;
pub const SITE_LONG_N: usize = 5;
pub const SITE_MAX_NS: usize = 6;
/// The hold histogram's bucket bounds (µs; the last bucket is open): how long one service of a site
/// held the owner (`makepad inspect <pid> owner`)
pub const HOLD_EDGES_US: [u64; 8] = [100, 500, 1_000, 2_000, 5_000, 10_000, 20_000, 50_000];
pub const HOLD_BUCKETS: usize = HOLD_EDGES_US.len() + 1;
/// the first of the hold histogram's fields
pub const SITE_HIST: usize = 7;
/// ns of the site's services in owner waits (`pump_wait`, the outermost of each service)
pub const SITE_PUMP_NS: usize = SITE_HIST + HOLD_BUCKETS;
const SITE_FIELDS: usize = SITE_PUMP_NS + 1;

/// The owner's waits inside requests by (wait site, request site): what a request held the owner
/// for without running (a back end in flight, a query another thread runs, the front lock), and the
/// requests the wait served meanwhile (Job and Publish only: never main's program requests).
pub struct PumpAcc {
    site: std::sync::atomic::AtomicPtr<std::panic::Location<'static>>,
    req: std::sync::atomic::AtomicPtr<std::panic::Location<'static>>,
    /// [waits, ns, ns serving requests inside them, the longest ns]
    pub acc: [AtomicU64; 4],
}
const PUMPS_N: usize = 64;
static PUMPS: [PumpAcc; PUMPS_N] = [const { PumpAcc { site: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()), req: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()), acc: [const { AtomicU64::new(0) }; 4] } }; PUMPS_N];

/// The request site of a wait outside every request (the owner loop's own work: constants it
/// drains): rows name a request site, never null (a claimed row's null request means "not named
/// yet"). A marker address, never read through.
static BETWEEN_REQUESTS: u8 = 0;
fn between_requests() -> *const std::panic::Location<'static> {
    &BETWEEN_REQUESTS as *const u8 as *const std::panic::Location<'static>
}

fn pump_acc(site: *const std::panic::Location<'static>, req: *const std::panic::Location<'static>) -> &'static PumpAcc {
    let req = if req.is_null() { between_requests() } else { req };
    let h = ((site as usize >> 3) ^ (req as usize >> 5)).wrapping_mul(0x9e37_79b9) % (PUMPS_N - 1);
    for k in 0..PUMPS_N - 1 {
        let row = &PUMPS[(h + k) % (PUMPS_N - 1)];
        // a row is claimed by its site, then names its request site (readers skip a half-made row)
        match row.site.compare_exchange(std::ptr::null_mut(), site as *mut _, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                row.req.store(req as *mut _, Ordering::Release);
                return row;
            }
            Err(c) if c as *const _ == site => {
                let mut r = row.req.load(Ordering::Acquire);
                while r.is_null() {
                    std::hint::spin_loop();
                    r = row.req.load(Ordering::Acquire);
                }
                if r as *const _ == req {
                    return row;
                }
            }
            Err(_) => {}
        }
    }
    &PUMPS[PUMPS_N - 1]
}

/// The owner-wait table as (wait site, request site, [waits, ns, serving ns, longest ns]) rows; a
/// wait outside every request has a null request site.
pub fn pump_rows() -> Vec<(*const std::panic::Location<'static>, *const std::panic::Location<'static>, [u64; 4])> {
    let none = between_requests();
    PUMPS.iter().filter(|r| r.acc[0].load(Ordering::Relaxed) > 0).map(|r| {
        let req = r.req.load(Ordering::Acquire) as *const std::panic::Location<'static>;
        (r.site.load(Ordering::Acquire) as *const _, if req == none { std::ptr::null() } else { req }, std::array::from_fn(|i| r.acc[i].load(Ordering::Relaxed)))
    }).collect()
}

/// The hold histogram's bucket of a service of `ns`.
pub fn hold_bucket(ns: u64) -> usize {
    HOLD_EDGES_US.iter().position(|&us| ns < us * 1000).unwrap_or(HOLD_EDGES_US.len())
}

/// The site table as (site, class, counters) rows, for the `owner` answer (atomics only).
pub fn site_rows() -> Vec<(*const std::panic::Location<'static>, u8, [u64; SITE_FIELDS])> {
    let mut out = Vec::new();
    for row in SITES.iter() {
        let n = row.acc[SITE_REQS].load(Ordering::Relaxed);
        if n == 0 {
            continue;
        }
        let mut a = [0u64; SITE_FIELDS];
        for (i, v) in row.acc.iter().enumerate() {
            a[i] = v.load(Ordering::Relaxed);
        }
        out.push((row.site.load(Ordering::Acquire) as *const _, row.class.load(Ordering::Relaxed), a));
    }
    out
}
/// main's queue delay (after the first present) by what the owner served when it asked: per class,
/// and the owner idle (last row): [waits, ns]
pub static MAIN_BEHIND: [[AtomicU64; 2]; CLASSES + 1] = [const { [const { AtomicU64::new(0) }; 2] }; CLASSES + 1];

/// The table row of `site` (entered on first use).
pub fn site_acc(site: *const std::panic::Location<'static>, class: Class) -> &'static SiteAcc {
    let h = (site as usize >> 3).wrapping_mul(0x9e37_79b9) % (SITES_N - 1);
    for k in 0..SITES_N - 1 {
        let row = &SITES[(h + k) % (SITES_N - 1)];
        let cur = row.site.load(Ordering::Acquire);
        if cur as *const _ == site {
            return row;
        }
        if cur.is_null() {
            match row.site.compare_exchange(std::ptr::null_mut(), site as *mut _, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    row.class.store(class as u8, Ordering::Relaxed);
                    return row;
                }
                Err(c) if c as *const _ == site => return row,
                Err(_) => continue,
            }
        }
    }
    &SITES[SITES_N - 1]
}

/// (owner) O1 optimisation time spent inside the request being served: charged to its site.
pub fn note_owner_opt(ns: u64) {
    if !is_owner() {
        return;
    }
    let site = NOW_SITE.load(Ordering::Relaxed);
    if site.is_null() {
        return;
    }
    let class = CLASS_OF[NOW_CLASS.load(Ordering::Relaxed).min(CLASSES as u8 - 1) as usize];
    site_acc(site, class).acc[SITE_OPT_NS].fetch_add(ns, Ordering::Relaxed);
}

/// The run summary's `owner by site` rows: the `n` sites with the most owner time, plus the main
/// thread's queue delay by what it was behind.
pub fn sites_summary(n: usize) -> String {
    let mut rows: Vec<(u64, String)> = Vec::new();
    for row in SITES.iter() {
        let site = row.site.load(Ordering::Acquire);
        let a = |i: usize| row.acc[i].load(Ordering::Relaxed);
        if a(SITE_REQS) == 0 {
            continue;
        }
        // SAFETY: only &'static Locations are stored
        let name = match unsafe { site.as_ref() } {
            Some(l) => format!("{}:{}", l.file().rsplit('/').next().unwrap_or(""), l.line()),
            None => "other".to_string(),
        };
        let c = CLASS_NAMES[row.class.load(Ordering::Relaxed) as usize % CLASSES];
        rows.push((a(SITE_NS).max(a(SITE_BEHIND_NS)), format!("{} {} {}x {:.0} ms (O1 opt {:.0} ms, {} of 1 ms or more, longest {:.1} ms), main behind it {}x {:.0} ms",
            c, name, a(SITE_REQS), a(SITE_NS) as f64 / 1e6, a(SITE_OPT_NS) as f64 / 1e6, a(SITE_LONG_N), a(SITE_MAX_NS) as f64 / 1e6, a(SITE_BEHIND_N), a(SITE_BEHIND_NS) as f64 / 1e6)));
    }
    let mut by_behind: Vec<(u64, String)> = Vec::new();
    for row in SITES.iter() {
        let site = row.site.load(Ordering::Acquire);
        let ns = row.acc[SITE_BEHIND_NS].load(Ordering::Relaxed);
        if ns == 0 {
            continue;
        }
        // SAFETY: only &'static Locations are stored
        let name = match unsafe { site.as_ref() } {
            Some(l) => format!("{}:{}", l.file().rsplit('/').next().unwrap_or(""), l.line()),
            None => "other".to_string(),
        };
        by_behind.push((ns, format!("{} {} {}x {:.0} ms", CLASS_NAMES[row.class.load(Ordering::Relaxed) as usize % CLASSES], name, row.acc[SITE_BEHIND_N].load(Ordering::Relaxed), ns as f64 / 1e6)));
    }
    by_behind.sort_by(|a, b| b.0.cmp(&a.0));
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    let b = |c: usize| format!("{} {}x {:.0} ms", if c == CLASSES { "idle" } else { CLASS_NAMES[c] }, MAIN_BEHIND[c][0].load(Ordering::Relaxed), MAIN_BEHIND[c][1].load(Ordering::Relaxed) as f64 / 1e6);
    format!("main's queue delay after the present by what the owner served: {}; most behind: {}; sites: {}",
        (0..=CLASSES).map(b).collect::<Vec<_>>().join(", "),
        by_behind.into_iter().take(8).map(|r| r.1).collect::<Vec<_>>().join("; "),
        rows.into_iter().take(n).map(|r| r.1).collect::<Vec<_>>().join("; "))
}

// ------------------------------------------------------------ recent requests (diagnostics)

/// The owner's recently served requests, always on (a hitch names what the owner served while the
/// UI thread waited for it: `served_during`). Two rings: every request, and the long ones (>= 1 ms,
/// so a burst of short requests does not push a long one out). One writer (the owner thread);
/// readers on any thread use the per-entry sequence (a seqlock: odd while written, retried).
struct Served {
    seq: AtomicU64,
    class: AtomicU8,
    from: AtomicU64,
    site: std::sync::atomic::AtomicPtr<std::panic::Location<'static>>,
    t0: AtomicU64,
    t1: AtomicU64,
}

const RECENT_N: usize = 64;
const LONG_NS: u64 = 1_000_000;
static RECENT: [Served; RECENT_N] = [const { Served::new() }; RECENT_N];
static RECENT_LONG: [Served; RECENT_N] = [const { Served::new() }; RECENT_N];
static RECENT_AT: AtomicU64 = AtomicU64::new(0);
static RECENT_LONG_AT: AtomicU64 = AtomicU64::new(0);

impl Served {
    const fn new() -> Served {
        Served {
            seq: AtomicU64::new(0),
            class: AtomicU8::new(0),
            from: AtomicU64::new(0),
            site: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            t0: AtomicU64::new(0),
            t1: AtomicU64::new(0),
        }
    }

    /// (owner only) the seqlock's writer: odd sequence, fields, even sequence (Release)
    fn write(&self, class: u8, from: u64, site: &'static std::panic::Location<'static>, t0: u64, t1: u64) {
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s + 1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.class.store(class, Ordering::Relaxed);
        self.from.store(from, Ordering::Relaxed);
        self.site.store(site as *const _ as *mut _, Ordering::Relaxed);
        self.t0.store(t0, Ordering::Relaxed);
        self.t1.store(t1, Ordering::Relaxed);
        self.seq.store(s + 2, Ordering::Release);
    }

    /// a consistent copy, or None (being written, or never written)
    fn read(&self) -> Option<(u8, u64, *const std::panic::Location<'static>, u64, u64)> {
        let s1 = self.seq.load(Ordering::Acquire);
        if s1 == 0 || s1 & 1 == 1 {
            return None;
        }
        let r = (self.class.load(Ordering::Relaxed), self.from.load(Ordering::Relaxed), self.site.load(Ordering::Relaxed) as *const _, self.t0.load(Ordering::Relaxed), self.t1.load(Ordering::Relaxed));
        std::sync::atomic::fence(Ordering::Acquire);
        (self.seq.load(Ordering::Relaxed) == s1).then_some(r)
    }
}

fn note_served(class: Class, from: u64, site: &'static std::panic::Location<'static>, t0: u64, t1: u64) {
    let i = RECENT_AT.fetch_add(1, Ordering::Relaxed) as usize % RECENT_N;
    RECENT[i].write(class as u8, from, site, t0, t1);
    if t1.saturating_sub(t0) >= LONG_NS {
        let i = RECENT_LONG_AT.fetch_add(1, Ordering::Relaxed) as usize % RECENT_N;
        RECENT_LONG[i].write(class as u8, from, site, t0, t1);
    }
}

/// What the owner served while a thread waited from `t0` to `t1` (wall ns) as a JSON array, longest
/// overlap first (at most 4): class, requester thread, call site, ms into the wait it began
/// (negative: before), its length and its overlap with the wait; a request still being served is
/// `"running":true`. Requests the rings no longer hold are missing (a wait behind more than 64
/// requests of >= 1 ms).
pub fn served_during(t0: u64, t1: u64) -> String {
    let mut rows: Vec<(u64, u8, u64, *const std::panic::Location<'static>, u64, u64, bool)> = Vec::new();
    for e in RECENT.iter().chain(RECENT_LONG.iter()) {
        if let Some((c, from, site, a, b)) = e.read() {
            let ov = b.min(t1).saturating_sub(a.max(t0));
            if ov > 0 && !rows.iter().any(|r| r.4 == a && r.2 == from) {
                rows.push((ov, c, from, site, a, b, false));
            }
        }
    }
    // the request on the owner now (the innermost one when it serves nested inside a wait)
    let (c, from, site, a) = (NOW_CLASS.load(Ordering::Relaxed), NOW_FROM.load(Ordering::Relaxed), NOW_SITE.load(Ordering::Relaxed) as *const _, NOW_T0.load(Ordering::Relaxed));
    if c != u8::MAX && a != 0 && a < t1 {
        let now = crate::jit::wall_ns();
        rows.push((t1.min(now).saturating_sub(a.max(t0)), c, from, site, a, now, true));
    }
    rows.sort_by(|x, y| y.0.cmp(&x.0));
    let ms = |ns: i128| ns as f64 / 1e6;
    let out: Vec<String> = rows.iter().take(4).map(|&(ov, c, from, site, a, b, running)| {
        let site = unsafe { site.as_ref() }.map_or("?".to_string(), |l| format!("{}:{}", l.file().rsplit('/').next().unwrap_or(""), l.line()));
        format!(
            "{{\"class\":\"{}\",\"thread\":{},\"site\":{},\"began_ms\":{:.1},\"ms\":{:.1},\"overlap_ms\":{:.1}{}}}",
            CLASS_NAMES.get(c as usize).copied().unwrap_or("?"),
            crate::inspect::json_str(&crate::os::thread::name(from)),
            crate::inspect::json_str(&site),
            ms(a as i128 - t0 as i128),
            ms(b.saturating_sub(a) as i128),
            ms(ov as i128),
            if running { ",\"running\":true" } else { "" }
        )
    }).collect();
    format!("[{}]", out.join(","))
}

thread_local! {
    /// rule I-CALL (OWNERARCH.DESIGN.md §3.2): this thread runs the path from a JIT call to existing
    /// code (rt_hot), where nothing may wait: a request to the owner there is a bug (debug check)
    static NO_WAIT: Cell<bool> = const { Cell::new(false) };
}

/// Marks the calling thread's I-CALL path (rt_hot) while it lives.
pub struct NoWait(bool);

impl NoWait {
    #[inline]
    pub fn enter() -> NoWait {
        NoWait(NO_WAIT.try_with(|n| n.replace(true)).unwrap_or(false))
    }
}

impl Drop for NoWait {
    #[inline]
    fn drop(&mut self) {
        let _ = NO_WAIT.try_with(|n| n.set(self.0));
    }
}

thread_local! {
    static IS_OWNER: Cell<bool> = const { Cell::new(false) };
    /// owner: ns the request being served spent in owner waits so far (SITE_PUMP_NS)
    static PUMPED: Cell<u64> = const { Cell::new(0) };
    /// owner: the threads whose requests are open on its stack, outermost first (each waits for
    /// its request: `stack_blocks`)
    static OPEN_FOR: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
    /// owner: the request being served (class, requester) and how many are open on its stack
    static SERVING: Cell<(Class, u64)> = const { Cell::new((Class::Program, 0)) };
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    /// owner: its own work between two requests runs (the drains, `owner_loop`): a request a wait
    /// of it serves is nested, as one served inside an earlier request's wait
    static OWN_WORK: Cell<bool> = const { Cell::new(false) };
    /// leaf locks this thread holds (`Leaf`)
    static LEAVES: Cell<u32> = const { Cell::new(0) };
    /// owner: the request being served is background work (Req::bg)
    static SERVING_BG: Cell<bool> = const { Cell::new(false) };
    /// owner: the request being served (a Req; 0: none)
    static SERVING_REQ: Cell<usize> = const { Cell::new(0) };
    /// a publish runs on this thread (`publish`: PUB_STRICT, `publish_or_bail`: PUB_BAIL, 0: none)
    static PUBLISHING: Cell<u8> = const { Cell::new(0) };
    static RELAX_THREAD: Cell<Option<Worker>> = const { Cell::new(None) };
}

// ------------------------------------------------------------ I-PURE census

/// What background work makes the owner do that pure-or-bail (OWNERARCH.DESIGN.md §3.2 rule 3)
/// would refuse, counted before the rule exists so its bail rate is known (§4 risks):
/// - `PURE_BG_FRONT`: a build opened (begin_build) while serving background work (a publish's
///   take of RIR lowered off the owner opens one too);
/// - `PURE_BG_EVAL`: a constant or static initializer evaluated (not memoised) while serving
///   background work: background reading an unevaluated constant, a bail;
/// - `PURE_BG_JIT`: JIT code run while serving background work (includes the code initializers
///   of PURE_BG_EVAL): a bail;
/// - `PURE_AHEAD_BAIL`: a lowering ahead that unwound with NeedsUnit (bails today already);
/// - `PURE_BG_JOB`: Job requests from Relax's own threads (the denominator of their evaluations).
/// Counts are events, totals over the run; `PURE_AT_PRESENT` keeps them at the first present.
pub const PURE_BG_FRONT: usize = 0;
pub const PURE_BG_EVAL: usize = 1;
pub const PURE_BG_JIT: usize = 2;
pub const PURE_AHEAD_BAIL: usize = 3;
pub const PURE_BG_JOB: usize = 4;
pub const PURE_N: usize = 5;
pub const PURE_NAMES: [&str; PURE_N] = ["bg_fronts", "bg_evals", "bg_jit_calls", "ahead_needs_unit", "bg_jobs"];
pub static PURE_BAILS: [AtomicU64; PURE_N] = [const { AtomicU64::new(0) }; PURE_N];
pub static PURE_AT_PRESENT: [AtomicU64; PURE_N] = [const { AtomicU64::new(0) }; PURE_N];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Worker { Program, Compiler, Prewarm }

fn relax_thread() -> Worker {
    RELAX_THREAD
        .try_with(|r| match r.get() {
            Some(worker) => worker,
            None => {
                #[cfg(unix)]
                let mut buf = [0; 64];
                #[cfg(unix)]
                let name = {
                    let len = crate::os::thread::own_name(&mut buf);
                    std::str::from_utf8(&buf[..len]).unwrap_or_default()
                };
                #[cfg(windows)]
                let name = crate::os::thread::name(me());
                // pool::scope uses run-jit-* workers even for a host prewarm.
                let worker = if name.starts_with("jit-o3-prewarm") || name.starts_with("o3-")
                    || name.starts_with("run-o3-") || name.starts_with("run-jit-") || name.starts_with("pool-") {
                    Worker::Prewarm
                } else if name.starts_with("run-") || name.starts_with("gandalf") {
                    Worker::Compiler
                } else {
                    Worker::Program
                };
                r.set(Some(worker));
                worker
            }
        })
        .unwrap_or(Worker::Program)
}

/// A prewarm worker can execute JIT code without running an interactive domain.
pub(crate) fn background_thread() -> bool {
    is_owner() || relax_thread() != Worker::Program && !foreground_thread()
}

/// A domain thread may have inherited the name of the host that started it.
pub(crate) fn foreground_thread() -> bool {
    !is_owner() && (crate::jit::MAIN_TID.load(Ordering::Relaxed) == crate::os::thread::current()
        || crate::domain::foreground_domain() && relax_thread() != Worker::Prewarm)
}

fn is_background_request(class: Class) -> bool {
    match class {
        Class::Background => true,
        // A shared pool worker may instead be doing a job promoted by a waiter.
        // Consult the current job on each request, even with its thread name cached.
        Class::Program => relax_thread() == Worker::Prewarm && !foreground_thread()
            && (crate::pool::current_job_label().is_none() || crate::pool::current_class() == makepad_cpu_budget::BACKGROUND),
        Class::Publish | Class::Job => background_thread(),
    }
}

// ------------------------------------------------------------ publish (rule I-PUB)

const PUB_STRICT: u8 = 1;
const PUB_BAIL: u8 = 2;

pub use crate::preempt::PublishBail;

/// The bail counts of `publish_or_bail`, by cause (run summary): a front, an initializer, JIT code,
/// a wait (request, pump, front write), and builds dropped whole after their rounds
pub static BAILS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
pub const BAIL_NAMES: [&str; 5] = ["front", "initializer", "jit", "wait", "dropped"];
pub const BAIL_DROPPED: usize = 4;

thread_local! {
    /// the fronts the left-out candidates of the take being served needed (note_needs)
    static TAKE_NEEDS: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// (inside a take) a candidate it left out needed fronts for `slots`: its thread makes them for
/// the next round (take_needs)
pub fn note_needs(slots: Vec<u32>) {
    let _ = TAKE_NEEDS.try_with(|n| {
        let mut n = n.borrow_mut();
        for s in slots {
            if !n.contains(&s) {
                n.push(s);
            }
        }
    });
}

/// Drops the fronts a take noted when it ends (they are its own: a later request on the owner never
/// sees them)
struct ClearNeeds;
impl Drop for ClearNeeds {
    fn drop(&mut self) {
        let _ = TAKE_NEEDS.try_with(|n| n.borrow_mut().clear());
    }
}

/// (inside a take) the fronts noted so far
pub fn take_needs() -> Vec<u32> {
    TAKE_NEEDS.try_with(|n| std::mem::take(&mut *n.borrow_mut())).unwrap_or_default()
}

struct Publishing(u8);

impl Publishing {
    fn enter(mode: u8) -> Publishing {
        Publishing(PUBLISHING.with(|p| p.replace(mode)))
    }
}

impl Drop for Publishing {
    fn drop(&mut self) {
        let _ = PUBLISHING.try_with(|p| p.set(self.0));
    }
}

/// Called by the operations a publish may not run (a front's type check and lowering, an
/// initializer, JIT code, a request, a pump, a front write). Inside `publish` it is a bug (panic);
/// inside `publish_or_bail` the publish ends (PublishBail) and its caller fronts `slot` off the
/// owner or drops its build.
/// Resumes a request's panic on the requester. On Android a panic cannot unwind through JIT
/// frames (the process aborts with "failed to initiate panic"), and the owner's hook is silent:
/// the panic's message is said first, so the abort names its cause.
fn resume_said(p: Box<dyn std::any::Any + Send>) -> ! {
    if cfg!(target_os = "android") {
        let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned());
        if let Some(msg) = msg { eprintln!("relax: a request on the owner panicked: {msg}"); }
    }
    std::panic::resume_unwind(p)
}

#[inline]
#[track_caller]
pub fn forbid_in_publish(what: &'static str, slot: u32) {
    forbid_in_publish_at(std::panic::Location::caller(), what, slot)
}

/// `forbid_in_publish` for what the code at `at` asks for.
#[inline]
fn forbid_in_publish_at(at: &'static std::panic::Location<'static>, what: &'static str, slot: u32) {
    match PUBLISHING.try_with(|p| p.get()).unwrap_or(0) {
        0 => {}
        PUB_BAIL => {
            let cause = match what {
                "front" => 0,
                "initializer" => 1,
                "jit" => 2,
                _ => 3,
            };
            BAILS[cause].fetch_add(1, Ordering::Relaxed);
            // RELAX_BAIL_TRACE: where a background take bailed (diagnosis of the bail rate)
            static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *TRACE.get_or_init(|| std::env::var_os("RELAX_BAIL_TRACE").is_some()) {
                eprintln!("relax bail: {} (slot {}) at\n{}", what, slot, std::backtrace::Backtrace::force_capture());
                eprintln!("{}", crate::inspect::report_stack());
            }
            // (a wait's slot is the one in flight: no front of it helps)
            let (slots, flight) = match slot {
                u32::MAX => (Vec::new(), None),
                s if what == "a wait" => (Vec::new(), Some(s)),
                s => (vec![s], None),
            };
            std::panic::resume_unwind(Box::new(PublishBail { what, slots, builds: Vec::new(), flight }))
        }
        _ => {
            // said here, before it unwinds: on the owner the panic hook is silent (a request's
            // panic resumes in its requester, where no hook runs)
            eprintln!("relax: BUG: {} inside a publish to the compiler's owner at {}:{} (rule I-PUB), slot {}", what, at.file(), at.line(), slot);
            crate::inspect::flightrec::event("ipub.violation", what, slot as u64, at.line() as u64);
            // (with the stack: where the publish was entered from)
            panic!("relax: {} inside a publish to the compiler's owner at {} (rule I-PUB: a publish is bounded and never runs a front, an initializer, JIT code or a wait)\n{}", what, at, std::backtrace::Backtrace::force_capture())
        }
    }
}

/// Called on entry to owner work that runs what `forbid_in_publish` guards for some inputs only (a
/// warm-cache link: a static's initializer when the cache has no value for it). Inside `publish`
/// it is a bug whatever the input, so it panics on the first call, not on the rare input that
/// reaches the guarded operation; inside `publish_or_bail` that operation bails when it is reached.
#[inline]
#[track_caller]
pub fn forbid_in_strict_publish(what: &'static str, slot: u32) {
    if PUBLISHING.try_with(|p| p.get()).unwrap_or(0) == PUB_STRICT {
        forbid_in_publish(what, slot)
    }
}

/// Inside the take of a background build (`publish_or_bail`): a front bails it.
#[inline]
pub fn bailing() -> bool {
    PUBLISHING.try_with(|p| p.get()).unwrap_or(0) == PUB_BAIL
}

/// Runs `f` on the owner as a publish (rule I-PUB) and returns its result: bounded bookkeeping or
/// an install. `f` may not run what `forbid_in_publish` guards; doing so panics.
#[track_caller]
pub fn publish<R>(f: impl FnOnce() -> R) -> R {
    let site = std::panic::Location::caller();
    let mut f = Some(f);
    let mut out: Option<R> = None;
    publish_dyn(site, &mut || out = Some((f.take().unwrap())()));
    out.unwrap()
}

/// `publish`, one copy for every closure.
fn publish_dyn(site: &'static std::panic::Location<'static>, run: &mut dyn FnMut()) {
    let ran = request_dyn(site, Class::Publish, None, Request::Normal, false, &mut || {
        let _p = Publishing::enter(PUB_STRICT);
        run()
    });
    // (no deadline and nothing to yield to: it ran)
    assert!(ran, "relax: a publish came back unserved");
}

/// `publish` for the take of a background build (rule I-PURE): Err when `f` reached an operation
/// a publish may not run (`PublishBail`: what, and the slot it needed a front for). On the owner
/// itself `f` is the owner's own work (`#[relax(O3, always)]`'s first build, inspect served
/// there): it runs as it is, unguarded.
#[track_caller]
pub fn publish_or_bail<R>(f: impl FnOnce() -> R) -> Result<R, PublishBail> {
    let site = std::panic::Location::caller();
    let mut f = Some(f);
    let mut out: Option<R> = None;
    publish_or_bail_dyn(site, &mut || out = Some((f.take().unwrap())()))?;
    Ok(out.unwrap())
}

/// `publish_or_bail`, one copy for every closure.
fn publish_or_bail_dyn(site: &'static std::panic::Location<'static>, run: &mut dyn FnMut()) -> Result<(), PublishBail> {
    if is_owner() || CHILD.load(Ordering::Relaxed) {
        run();
        return Ok(());
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ran = request_dyn(site, Class::Publish, None, Request::Normal, false, &mut || {
            let _p = Publishing::enter(PUB_BAIL);
            let _ = take_needs();
            let _clear = ClearNeeds;
            run()
        });
        assert!(ran, "relax: a publish came back unserved");
    }));
    match r {
        Ok(()) => Ok(()),
        Err(p) => match p.downcast::<PublishBail>() {
            Ok(b) => Err(*b),
            Err(p) => resume_said(p),
        },
    }
}

/// Counts census event `what` if the owner serves background work now (or, for `PURE_AHEAD_BAIL`,
/// always). One thread-local read on the paths that call it (builds, evaluations, JIT calls).
#[inline]
pub fn pure_note(what: usize) {
    if what == PURE_AHEAD_BAIL || SERVING_BG.try_with(|b| b.get()).unwrap_or(false) {
        PURE_BAILS[what].fetch_add(1, Ordering::Relaxed);
    }
}

/// The request being served is background work: a publish or Job of one of Relax's own threads.
pub fn serving_background() -> bool {
    SERVING_BG.try_with(|b| b.get()).unwrap_or(false)
}

/// The census at the first present (jit's present hook).
pub fn pure_mark_present() {
    for i in 0..PURE_N {
        PURE_AT_PRESENT[i].store(PURE_BAILS[i].load(Ordering::Relaxed), Ordering::Relaxed);
    }
}

/// The census as a JSON object (makepad inspect owner): totals and the part before the present.
pub fn pure_note_json() -> String {
    let mut out = String::from("{");
    for i in 0..PURE_N {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("\"{}\":[{},{}]", PURE_NAMES[i], PURE_BAILS[i].load(Ordering::Relaxed), PURE_AT_PRESENT[i].load(Ordering::Relaxed)));
    }
    out.push('}');
    out
}

/// Held with a leaf lock (a unit's `fn_create`): while it lives this thread may not wait for the
/// owner, pump, or serve requests -- a request served there may need the same lock (the owner
/// creating a slot pumped inside it and served a build that created a slot: self-deadlock). The
/// check is a thread-local read on the waiting paths only.
pub(crate) struct Leaf(());

impl Leaf {
    pub(crate) fn enter() -> Leaf {
        let _ = LEAVES.try_with(|l| l.set(l.get() + 1));
        Leaf(())
    }
}

impl Drop for Leaf {
    fn drop(&mut self) {
        let _ = LEAVES.try_with(|l| l.set(l.get() - 1));
    }
}

#[track_caller]
fn assert_no_leaf(what: &str) {
    if LEAVES.try_with(|l| l.get()).unwrap_or(0) > 0 {
        panic!("relax: {} while holding a leaf lock (fn_create): lock order violated, this would deadlock", what);
    }
}

fn me() -> u64 {
    // a request's thread may be named later, after it ended (os::thread::name)
    crate::os::thread::note_current();
    crate::os::thread::current()
}

/// This thread's id as the owner's queue names requesters.
pub(crate) fn current_thread() -> u64 { me() }

/// Is this the owner thread (or the only thread of a forked child)?
#[inline]
/// On the owner, inside a request it serves (its panics resume in the requester).
pub fn serving_request() -> bool {
    DEPTH.try_with(|d| d.get() > 0).unwrap_or(false)
}

pub fn is_owner() -> bool {
    IS_OWNER.try_with(|o| o.get()).unwrap_or(false)
}

/// The request being served on the owner: (class, requester).
pub fn serving() -> (Class, u64) {
    SERVING.with(|s| s.get())
}

/// (tests) work the owner runs once between two requests, beside its drains (`owner_loop`)
#[cfg(test)]
pub(crate) static OWN_WORK_TEST: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);
/// Runs once after the owner picks this thread's request and before it serves it.
#[cfg(test)]
pub(crate) static PICKED_TEST: std::sync::Mutex<Option<(u64, Box<dyn FnOnce() + Send>)>> = std::sync::Mutex::new(None);

/// A request served inside an earlier request's wait, or inside a wait of the owner's own work
/// between requests (owner only).
pub fn nested() -> bool {
    DEPTH.with(|d| d.get()) + OWN_WORK.with(|w| w.get()) as u32 > 1
}

/// The owner's request depth on this thread, zero off the owner or outside a request.
pub fn depth() -> u32 {
    DEPTH.try_with(|d| d.get()).unwrap_or(0)
}

/// Is the main thread the one this work is for (it runs on main, or the owner serves main)?
pub fn for_main() -> bool {
    let main = crate::jit::MAIN_TID.load(Ordering::Relaxed);
    main != 0 && if is_owner() { serving().1 == main } else { me() == main }
}

/// A Job, Program or Publish is queued. Background work can yield at each
/// checkpoint without entering the queue or taking its lock.
pub fn program_waiting() -> bool {
    PRIORITY_QUEUED.load(Ordering::Relaxed) != 0
}

/// A demand front must not give way to a loader or a background publish.
fn demand_waiting() -> bool {
    FOREGROUND.load(Ordering::Relaxed) + MAIN_PUBLISH.load(Ordering::Relaxed) > 0
}

/// A UI request is queued: an install-ahead batch gives the owner back between links.
pub(crate) fn main_waiting() -> bool {
    MAIN_QUEUED.load(Ordering::Relaxed) + MAIN_PUBLISH.load(Ordering::Relaxed) > 0
}

/// A request waits now that long work on the owner (the cache's mid-run writes, the settle
/// rebuild) gives the owner back for, at its next check: what `demand_waiting` counts, or a Job
/// a thread waits for (a back end's constant or static, a report, inspect). Background publishes,
/// posted requests and probes of a free owner (`call_within` 0, which are withdrawn rather than
/// waited for) wait for the work to end. (A startup write held the owner 4.7 s with a
/// back end's Job queued, since it stopped only for program requests.)
pub fn request_waiting() -> bool {
    demand_waiting() || JOBS_WAITING.load(Ordering::Relaxed) > 0
}

/// What the owner serves now (diagnostics): "idle", or the class and its requester's name.
pub fn serving_note() -> String {
    match NOW_CLASS.load(Ordering::Relaxed) {
        u8::MAX => "idle".to_string(),
        c => format!("{} for thread `{}`", CLASS_NAMES[c as usize], crate::os::thread::name(NOW_FROM.load(Ordering::Relaxed))),
    }
}

/// How long the owner thread has served its current request (0: idle).
pub fn serving_ns() -> u64 {
    if NOW_CLASS.load(Ordering::Relaxed) == u8::MAX { return 0; }
    crate::jit::wall_ns().saturating_sub(NOW_T0.load(Ordering::Relaxed))
}

/// `serving_note` with the site of the request served (atomics only: an abort's report, which
/// names what kept the owner from its lookups).
pub fn serving_detail() -> String {
    // SAFETY: only &'static Locations are stored
    match unsafe { NOW_SITE.load(Ordering::Relaxed).as_ref() } {
        Some(site) if NOW_CLASS.load(Ordering::Relaxed) != u8::MAX => format!("{}, asked at {}:{}", serving_note(), site.file(), site.line()),
        _ => serving_note(),
    }
}

/// The request queue as a JSON object (makepad inspect; without taking the queue's lock):
/// queued requests, of which foreground (main + app) and main; and `demand`, 1 while a thread of
/// the program is inside a demand compile (a first call's lazy compile, from its first request
/// until it runs the code). A queued request is only part of that wait: once the owner served it,
/// the thread still waits on its compile until it runs again, and an app whose threads
/// wait so is not idle (makepad_test's idle rule reads it). `check` is 1 until the running app check
/// publishes its verdict, even when the app has already presented.
pub fn queued_note() -> String {
    format!(
        "{{\"total\":{},\"foreground\":{},\"main\":{},\"demand\":{},\"check\":{}}}",
        QUEUED_N.load(Ordering::Relaxed),
        FOREGROUND.load(Ordering::Relaxed),
        MAIN_QUEUED.load(Ordering::Relaxed),
        u8::from(crate::jit::demand_compile_age().0),
        u8::from(crate::check::app_check_running())
    )
}

/// The queued requests as `class:thread` (diagnostics: an allocator swap's long wait names them).
pub fn queued_detail() -> String {
    let q = Q.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for (c, lane) in q.lanes.iter().enumerate() {
        for r in lane {
            let from = unsafe { (*(*r as *const Req)).from };
            out.push(format!("{}:{}", CLASS_NAMES[c], crate::os::thread::name(from)));
        }
    }
    out.join(" ")
}

/// What the main thread's longest post-present wait was behind (diagnostics).
pub fn main_wait_behind() -> String {
    match MAIN_WAIT_BEHIND.load(Ordering::Relaxed) {
        u64::MAX => "-".to_string(),
        // (u8::MAX: the owner was idle when main's request was queued)
        0xff => "idle".to_string(),
        c => CLASS_NAMES[c as usize].to_string(),
    }
}

/// The owner thread's id (0: not started).
pub fn owner_tid() -> u64 {
    OWNER_TID.load(Ordering::Relaxed)
}

/// Starts the owner thread (once; every unit shares it).
pub fn start() {
    STARTED.call_once(|| {
        // The blocking context retains the owner's thread handle, including its name.
        let _k = crate::zone_alloc::kept();
        crate::query::set_wait_hook(crate::query::WaitHook { on_owner: is_owner, pump: pump_latch, wake, me });
        makepad_cpu_budget::set_wait_hook(crate::waits::token_wait);
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("run-owner".into())
            .stack_size(256 << 20)
            .spawn(move || {
                {
                    let _k = crate::zone_alloc::kept();
                    // std's blocking context is set up once, in the kept heap, on this thread.
                    let (_tx, rx) = std::sync::mpsc::sync_channel::<()>(0);
                    let _ = rx.recv_timeout(std::time::Duration::ZERO);
                }
                let _z = crate::zone_alloc::compiler_thread();
                IS_OWNER.with(|o| o.set(true));
                OWNER_TID.store(me(), Ordering::SeqCst);
                // (one of the JIT's own threads: it claims its row of the wait registry marked so)
                crate::waits::mark_jit_thread();
                let _ = OWNER_THREAD.set(std::thread::current());
                crate::jit::ensure_altstack();
                // the UI thread waits on this thread for every lazy compile: it runs in the UI's
                // class (macOS: user-interactive QoS), whoever's request it serves, so a busy machine
                // does not starve the one thread the UI waits behind
                makepad_cpu_budget::set_ui_thread();
                let _ = crate::zone_alloc::kept_with(|| tx.send(()));
                // a panic outside a request (serve catches those) ends the process with a report:
                // a dead owner would leave every requester waiting forever
                crate::lifeline::run("run-owner", crate::lifeline::OnPanic::Fatal, || owner_loop());
            })
            .expect("relax: cannot start the compiler's owner thread");
        *OWNER_JOIN.lock().unwrap_or_else(|e| e.into_inner()) = Some(thread);
        let _ = rx.recv();
    });
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    crate::os::fault::start_abort_reporter();
    #[cfg(unix)]
    crate::os::progsig::start();
}

/// The owner thread ends (`run_end`): every thread that asked it for something has ended. The next
/// run's `start` makes another.
pub(crate) fn stop() {
    if !STARTED.is_completed() {
        return;
    }
    STOP.store(true, Ordering::SeqCst);
    {
        let _q = Q.lock().unwrap_or_else(|e| e.into_inner());
        WAKE.notify_one();
    }
    if let Some(thread) = OWNER_JOIN.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = thread.join();
    }
    Q.lock().unwrap_or_else(|e| e.into_inner()).void = false;
}

/// The run ends (`run_end`), its unit about to retire: every task posted to the owner (`post`,
/// `post_queued`) and not yet run goes unrun from here, and so does any posted later, until the
/// owner stops. They are the run's own work, and some hold its unit's address: a real-time reach's
/// next step, posted by the step before it behind the unit's retirement, ran on the freed unit
/// ("a posted compiler task panicked: write_code: ... is not code memory", a run that ended in
/// place before its first frame, 11-21). A task running now ends first: the retirement is the
/// owner's next request after it. The flag is the owner queue's (`Queue::void`), which the run's
/// end resets with the queue (`reset_statics`): no static of its own for a restart to remember.
pub(crate) fn void_posts() {
    Q.lock().unwrap_or_else(|e| e.into_inner()).void = true;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request { Normal, Demand, Load }

/// Job and Publish can release resources an owner pump is waiting for.
/// Only independent program work can move to the speculative lane.
fn classify(class: Class) -> (Class, bool) {
    let bg = is_background_request(class);
    if bg && class == Class::Program && !exit_active() && crate::jit::paused_for() != crate::os::thread::current() {
        (Class::Background, true)
    } else {
        (class, bg)
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static LOAD_MAX_CPU: Cell<u64> = const { Cell::new(0) };
}

/// One complete loader transaction. Go back through the queue for every step,
/// even on a host where the desktop thread is not MAIN_TID.
#[track_caller]
pub(crate) fn load<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(test)]
    let f = || {
        let start = relax_session::clock::cpu_ns();
        let result = f();
        let elapsed = relax_session::clock::cpu_ns().saturating_sub(start);
        LOAD_MAX_CPU.with(|n| n.set(n.get().max(elapsed)));
        result
    };
    request(std::panic::Location::caller(), Class::Program, None, Request::Load, false, f).unwrap()
}

/// Runs `f` on the owner thread and returns its result (its panic resumes here). On the owner it
/// runs at once (nested: constant evaluation's JIT code compiling what it calls). The caller
/// waits, so `f` may borrow its locals (as `std::thread::scope`'s threads do).
#[track_caller]
pub fn call<R>(class: Class, f: impl FnOnce() -> R) -> R {
    request(std::panic::Location::caller(), class, None, Request::Normal, false, f).unwrap()
}

/// `call` for a program thread's lazy compile front: served outermost, it may give the owner back
/// instead of waiting there for a build another thread runs while program requests queue behind
/// it (`yield_for_build`). None: it did, and that build has ended since; the caller asks again. The
/// UI's front is never given back (it would queue behind the requests it let go first).
#[track_caller]
pub fn call_or_yield<R>(class: Class, f: impl FnOnce() -> R) -> Option<R> {
    request(std::panic::Location::caller(), class, None, Request::Demand, false, f)
}

/// `call`, unless the owner has not started it within `ms`: then it is withdrawn (None).
#[track_caller]
pub fn call_within<R>(class: Class, ms: u64, f: impl FnOnce() -> R) -> Option<R> {
    // (at least 2 ms: an idle owner picks a request up in microseconds; 0 means "only if the
    // owner is free now": a probe, which long work does not give way for)
    request(std::panic::Location::caller(), class, Some(std::time::Instant::now() + std::time::Duration::from_millis(ms.max(2))), Request::Normal, ms == 0, f)
}

/// `request_dyn` for a closure's result. Generic only here: `f` is compiled once, in the closure
/// both the owner's own path and the queued one call.
#[inline]
fn request<R>(site: &'static std::panic::Location<'static>, class: Class, deadline: Option<std::time::Instant>, kind: Request, probe: bool, f: impl FnOnce() -> R) -> Option<R> {
    let mut f = Some(f);
    let mut out: Option<R> = None;
    if !request_dyn(site, class, deadline, kind, probe, &mut || out = Some((f.take().unwrap())())) {
        return None;
    }
    Some(out.unwrap())
}

/// Runs `run` on the owner, for every caller and result type (one copy): at once on the owner,
/// queued from any other thread. False when the request was withdrawn or given back (`run` did not
/// run), and the caller asks again.
fn request_dyn(site: &'static std::panic::Location<'static>, class: Class, deadline: Option<std::time::Instant>, kind: Request, probe: bool, run: &mut dyn FnMut()) -> bool {
    forbid_in_publish_at(site, "a request", u32::MAX);
    debug_assert!(!NO_WAIT.try_with(|n| n.get()).unwrap_or(false), "relax: a request to the compiler's owner on a JIT call's path (rule I-CALL: rt_hot waits for nothing)");
    if is_owner() || CHILD.load(Ordering::Relaxed) {
        run();
        return true;
    }
    request_queued(site, class, deadline, kind, probe, run)
}

/// `request_dyn` past the owner's own path.
fn request_queued(site: &'static std::panic::Location<'static>, class: Class, deadline: Option<std::time::Instant>, kind: Request, probe: bool, run: &mut dyn FnMut()) -> bool {
    assert_no_leaf("a request to the compiler's owner");
    // the owner may wait for that read to take a front write: a waited request here deadlocks
    debug_assert!(!crate::run::capturing(), "relax: an owner request from the collected capture under its front read ({site})");
    // a front reader that must not wait (lowering ahead) gives the work back first; a back
    // end's finish is never refused (its slots stay in flight until it is served)
    if !class.is_finish() {
        crate::jit::lower_ahead_needs_unit_at(site);
        crate::preempt::point();
    }
    start();
    // SAFETY: the request is done (or withdrawn) before this frame returns; the owner runs the
    // closure only between this push and the Done store
    let run: *mut (dyn FnMut() + 'static) = unsafe { std::mem::transmute(run) };
    let (class, bg) = classify(class);
    let on_main = crate::jit::MAIN_TID.load(Ordering::Relaxed) == me();
    let ui = !bg && kind != Request::Load && !probe && foreground_thread();
    let main_after = on_main && matches!(class, Class::Program | Class::Publish) && crate::jit::FIRST_PRESENT.load(Ordering::Acquire) && !crate::jit::QUIT_SEEN.load(Ordering::Relaxed);
    let main_wait = main_after && class == Class::Program;
    // a thread waiting for its work on the owner is not a compile job meanwhile (an allocator
    // swap or fork waits for the jobs running; its work runs on the owner, which serves the
    // pauser): pure jobs (Job class) are, they hold front guards and queries
    let _idle = (!class.keeps_job()).then(crate::jit::JobIdle::enter);
    let req = Req {
        run,
        class,
        site,
        from: me(),
        ui,
        bg,
        ctx: crate::query::context_ptr(),
        rec: crate::jit::main_rec_target(),
        job: crate::pool::current_job(),
        state: AtomicU8::new(QUEUED),
        panic: Cell::new(None),
        panic_at: Cell::new(crate::lifeline::NO_PANIC_AT),
        waited: true,
        probe,
        yields: kind == Request::Demand && !ui,
        loader: kind == Request::Load,
        passes: Cell::new(None),
        yielded: Cell::new(None),
        waiter_class: if ui { makepad_cpu_budget::INTERACTIVE } else { thread_class() },
        reader: crate::jit::front_reads_held() > 0,
        t_push: if class == Class::Program && on_main { crate::jit::wall_ns().max(1) } else { 0 },
        t_main: if main_after { crate::jit::wall_ns().max(1) } else { 0 },
        t_serve: AtomicU64::new(0),
        t_done: AtomicU64::new(0),
        own_ahead: Cell::new(0),
        done: Mutex::new(false),
        wake: Condvar::new(),
    };
    let behind = NOW_CLASS.load(Ordering::Relaxed);
    let behind_own = if behind == u8::MAX { OWN_NOW.load(Ordering::Relaxed) } else { 0 };
    let behind_from = NOW_FROM.load(Ordering::Relaxed);
    // SAFETY: only &'static Locations are stored
    let behind_site = unsafe { NOW_SITE.load(Ordering::Relaxed).as_ref() };
    // a main-thread request asked while a real-time reach step runs (its queue delay is the
    // reach's cost to main: the trace's line per reach)
    let behind_rt = req.t_push != 0 && crate::jit::RT_STEPS_ON.load(Ordering::Relaxed) > 0;
    let t_req = std::time::Instant::now();
    let t0 = if main_wait { crate::jit::wall_ns() } else { 0 };
    let ui_wait = ui.then(crate::postframe::ui_wait);
    push(&req as *const Req as usize, class);
    let withdrawn = {
        let _w = crate::waits::begin(crate::waits::Kind::Owner, class as u64, OWNER_TID.load(Ordering::Relaxed), CLASS_NAMES[class as usize]);
        wait(&req, deadline)
    };
    drop(ui_wait);
    if req.t_push != 0 {
        let now = crate::jit::wall_ns();
        let w = now.saturating_sub(req.t_push);
        let done = req.t_done.load(Ordering::Relaxed);
        MAIN_ACC[0].fetch_add(1, Ordering::Relaxed);
        MAIN_ACC[1].fetch_add(w, Ordering::Relaxed);
        if done != 0 {
            MAIN_ACC[3].fetch_add(now.saturating_sub(done), Ordering::Relaxed);
        }
        let b = if w < 20_000 { 4 } else if w < 200_000 { 6 } else if w < 2_000_000 { 8 } else { 10 };
        MAIN_ACC[b].fetch_add(1, Ordering::Relaxed);
        MAIN_ACC[b + 1].fetch_add(w, Ordering::Relaxed);
        let served = req.t_serve.load(Ordering::Relaxed);
        if served != 0 {
            let q = served.saturating_sub(req.t_push);
            crate::jit::main_rec_behind(q, behind, behind_from, behind_site, behind_own);
            if behind_rt {
                crate::jit::rt_main_waited(q);
            }
        }
        crate::postframe::main_owner_wait(req.t_push, w);
    }
    // what main's program or publish request queued behind after the present: the class, and the
    // site of the request the owner was serving when it asked
    let served = req.t_serve.load(Ordering::Relaxed);
    if req.t_main != 0 && served != 0 {
        let q = served.saturating_sub(req.t_main);
        let c = if behind == u8::MAX { CLASSES } else { (behind as usize).min(CLASSES - 1) };
        MAIN_BEHIND[c][0].fetch_add(1, Ordering::Relaxed);
        MAIN_BEHIND[c][1].fetch_add(q, Ordering::Relaxed);
        if let Some(site) = behind_site {
            let row = site_acc(site, CLASS_OF[c.min(CLASSES - 1)]);
            row.acc[SITE_BEHIND_N].fetch_add(1, Ordering::Relaxed);
            row.acc[SITE_BEHIND_NS].fetch_add(q, Ordering::Relaxed);
        }
    }
    // makepad inspect: a real-time thread (an audio callback) that waited for the compiler
    if crate::inspect::events::watched() {
        let waited = std::time::Instant::now().duration_since(t_req);
        if waited.as_millis() >= 2 && crate::os::thread::realtime() {
            crate::inspect::events::emit(
                "rtstall",
                &format!("{}", me()),
                &format!(
                    "\"thread\":{},\"waited_ms\":{:.1},\"class\":\"{}\",\"owner_serves\":{},\"more\":[\"why-slow\",\"timeline start\"]",
                    crate::inspect::json_str(&crate::os::thread::name(me())),
                    waited.as_secs_f64() * 1e3,
                    CLASS_NAMES[class as usize],
                    crate::inspect::json_str(&serving_note())
                ),
            );
        }
    }
    if main_wait {
        let w = crate::jit::wall_ns() - t0;
        if MAIN_WAIT_MAX.fetch_max(w, Ordering::Relaxed) < w {
            MAIN_WAIT_BEHIND.store(behind as u64, Ordering::Relaxed);
        }
    }
    if withdrawn {
        return false;
    }
    match req.panic.take() {
        Some(p) if p.is::<crate::preempt::OwnerBusy>() => match req.yielded.take() {
            // a front that gave the owner back (`yield_for_build`): off the owner (and out of the job
            // count: `_idle`) it waits for that build to end, then its caller asks again
            Some(build) => {
                build.wait();
                false
            }
            // served nested and blocked by an earlier request on the owner: the requester's
            // work is cancelled as a preemption is (its queries too) and redone later. Only
            // Job requests are served nested, and those that can be blocked come from type
            // checks (a constant's value), which retry a preempted body.
            None => std::panic::resume_unwind(Box::new(crate::preempt::Preempted)),
        },
        Some(p) => {
            crate::lifeline::set_panic_at_raw(req.panic_at.get());
            resume_said(p)
        }
        None => true,
    }
}

/// Posts `f` to the owner and returns at once (it runs later, in class order).
#[track_caller]
pub fn post(class: Class, f: impl FnOnce() + Send + 'static) {
    if is_owner() && class != Class::Background {
        f();
        return;
    }
    post_queued(class, f);
}

/// `post`, but queued also on the owner for every class: work the
/// owner hands itself for later, after the requests waiting now.
#[track_caller]
pub fn post_queued(class: Class, f: impl FnOnce() + Send + 'static) {
    let mut f = Some(f);
    post_dyn(std::panic::Location::caller(), class, Box::new(move || (f.take().unwrap())()));
}

/// `post_queued`, one copy for every closure.
fn post_dyn(site: &'static std::panic::Location<'static>, class: Class, mut run: Box<dyn FnMut() + Send>) {
    if CHILD.load(Ordering::Relaxed) {
        run();
        return;
    }
    start();
    let run: Box<dyn FnMut()> = run;
    let (class, bg) = classify(class);
    let req = Box::new(Req {
        run: Box::into_raw(run),
        class,
        site,
        from: me(),
        ui: !bg && foreground_thread(),
        bg,
        ctx: std::ptr::null(),
        rec: std::ptr::null(),
        job: None,
        state: AtomicU8::new(QUEUED),
        panic: Cell::new(None),
        panic_at: Cell::new(crate::lifeline::NO_PANIC_AT),
        waited: false,
        probe: false,
        yields: false,
        loader: false,
        passes: Cell::new(None),
        yielded: Cell::new(None),
        waiter_class: makepad_cpu_budget::INTERACTIVE,
        reader: false,
        t_push: 0,
        t_main: 0,
        t_serve: AtomicU64::new(0),
        t_done: AtomicU64::new(0),
        own_ahead: Cell::new(0),
        done: Mutex::new(false),
        wake: Condvar::new(),
    });
    push(Box::into_raw(req) as usize, class);
}

fn push(r: usize, class: Class) {
    let mut q = Q.lock().unwrap_or_else(|e| e.into_inner());
    if class == Class::Program && is_owner() {
        let ahead = q.lanes[Class::Publish as usize].len().min(u32::MAX as usize) as u32;
        unsafe { (*(r as *const Req)).own_ahead.set(ahead) };
    }
    // a lane grows in the kept heap, whichever phase the requester is in
    crate::zone_alloc::kept_with(|| q.lanes[class as usize].push_back(r));
    if class != Class::Background {
        PRIORITY_QUEUED.fetch_add(1, Ordering::Relaxed);
    }
    if class == Class::Program {
        // SAFETY: the queue lock keeps the queued request alive.
        if !unsafe { (*(r as *const Req)).loader } { FOREGROUND.fetch_add(1, Ordering::Relaxed); }
        if from_ui(r) {
            MAIN_QUEUED.fetch_add(1, Ordering::Relaxed);
        }
    } else if class == Class::Publish && from_ui(r) {
        MAIN_PUBLISH.fetch_add(1, Ordering::Relaxed);
    } else if class == Class::Job && job_waited(r) {
        JOBS_WAITING.fetch_add(1, Ordering::Relaxed);
    }
    QUEUED_N.fetch_add(1, Ordering::SeqCst);
    // The owner sets ASLEEP under Q before waiting. A wake can preempt a
    // background producer immediately. Leave the queue available to both
    // the owner and any foreground caller before that handoff.
    let wake = OWNER_ASLEEP.load(Ordering::SeqCst);
    drop(q);
    crate::inspect::timeline::relax_wake(&WAKE as *const Condvar as usize);
    if wake { WAKE.notify_one(); }
}

fn dequeued(class: usize, r: usize) {
    QUEUED_N.fetch_sub(1, Ordering::SeqCst);
    if class != Class::Background as usize {
        PRIORITY_QUEUED.fetch_sub(1, Ordering::Relaxed);
    }
    if class == Class::Program as usize {
        // SAFETY: the queue lock keeps the dequeued request alive.
        if !unsafe { (*(r as *const Req)).loader } { FOREGROUND.fetch_sub(1, Ordering::Relaxed); }
        if from_ui(r) {
            MAIN_QUEUED.fetch_sub(1, Ordering::Relaxed);
        }
    } else if class == Class::Publish as usize && from_ui(r) {
        MAIN_PUBLISH.fetch_sub(1, Ordering::Relaxed);
    } else if class == Class::Job as usize && job_waited(r) {
        JOBS_WAITING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A queued request a thread waits for (not a posted one).
fn is_waited(r: usize) -> bool {
    // SAFETY: a queued request stays alive until the owner releases it
    unsafe { (*(r as *const Req)).waited }
}

/// A queued Job that counts in JOBS_WAITING: one a thread waits for, not a probe of a free owner.
fn job_waited(r: usize) -> bool {
    // SAFETY: a queued request stays alive until the owner releases it
    is_waited(r) && !unsafe { (*(r as *const Req)).probe }
}

/// A request asked by the program's main thread or an interactive domain.
fn from_ui(r: usize) -> bool {
    // SAFETY: a queued request stays alive until the owner releases it
    unsafe { (*(r as *const Req)).ui }
}

/// Waits for `req` to be done; true: withdrawn at the deadline before it started.
fn wait(req: &Req, deadline: Option<std::time::Instant>) -> bool {
    let behind_other = OWNER_SERVING.load(Ordering::Relaxed) && req.state.load(Ordering::Relaxed) == QUEUED;
    if !behind_other && !OWNER_ASLEEP.load(Ordering::Relaxed) && QUEUED_N.load(Ordering::Relaxed) <= 1 {
        for _ in 0..spin_iters(REQUESTER_SPIN_US) {
            if req.state.load(Ordering::Acquire) == RELEASED {
                return false;
            }
            std::hint::spin_loop();
        }
    }
    // A sleeping program thread lends its app token. A compile job holds none.
    let _lent = crate::pool::suspend();
    let mut done = req.done.lock().unwrap_or_else(|e| e.into_inner());
    while !*done {
        match deadline {
            Some(d) if req.state.load(Ordering::Acquire) == QUEUED => {
                let now = std::time::Instant::now();
                if now >= d {
                    drop(done);
                    let mut q = Q.lock().unwrap_or_else(|e| e.into_inner());
                    // the owner takes a request out of its lane under this mutex: still in the
                    // lane = not started
                    let lane = &mut q.lanes[req.class as usize];
                    if let Some(i) = lane.iter().position(|x| *x == req as *const Req as usize) {
                        lane.remove(i);
                        dequeued(req.class as usize, req as *const Req as usize);
                        return true;
                    }
                    drop(q);
                    done = req.done.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                done = req.wake.wait_timeout(done, d - now).unwrap_or_else(|e| e.into_inner()).0;
            }
            _ => done = req.wake.wait(done).unwrap_or_else(|e| e.into_inner()),
        }
    }
    drop(done);
    // The owner's last touch follows its unlock. The unlock's wake can put this thread on the
    // owner's CPU and preempt it right there, before that store: spinning then holds the CPU the
    // owner needs to make it (Linux, a large app's cold start: 8 s of the app thread's CPU in this loop,
    // most of it after the wait). A few spins, then yield.
    let mut spins = 0u32;
    while req.state.load(Ordering::Acquire) != RELEASED {
        if spins < 64 {
            spins += 1;
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// the owner's idle loop: everything, in class order
    Top,
    /// a wait inside a request: Job and Publish only (Class::keeps_job: what the awaited thread
    /// may be waiting for; a program thread's request waits for the owner's current one to end)
    Pump,
}

fn pick(q: &mut Queue, mode: Mode) -> Option<usize> {
    // the process ends (only the exit set's requests), or the program swaps its allocator (only
    // the pauser's): other threads' foreground and background requests wait
    let (only, pause) = match EXIT_TID.load(Ordering::Acquire) {
        0 => (crate::jit::paused_for(), true),
        e => (e, false),
    };
    let helper = EXIT_HELPER.load(Ordering::Acquire);
    // Interactive domains pass other program threads and background publishes.
    // A pump serves only their publishes (Class::keeps_job), as for any requester.
    if only == 0 && main_waiting() {
        for c in [Class::Program as usize, Class::Publish as usize] {
            if mode == Mode::Pump && !CLASS_OF[c].keeps_job() {
                continue;
            }
            let lane = &mut q.lanes[c];
            if let Some(i) = lane.iter().position(|r| from_ui(*r)) {
                let r = lane.remove(i).unwrap();
                dequeued(c, r);
                if i > 0 || q.lanes.iter().enumerate().any(|(k, l)| k != c && !l.is_empty()) {
                    MAIN_AHEAD.fetch_add(1, Ordering::Relaxed);
                }
                return Some(r);
            }
        }
    }
    // Program threads on an embedded host need not be MAIN_TID. Let their
    // calls and installs pass a loader or a prewarm publish. Bound passes
    // by the queue at the first turn so new arrivals cannot starve the head.
    if only == 0 && q.lanes[Class::Job as usize].is_empty() {
        let lanes = if mode == Mode::Top { &[Class::Program, Class::Publish][..] } else { &[Class::Publish][..] };
        if let Some(head) = lanes.iter().find_map(|&c| q.lanes[c as usize].front().copied()) {
            // SAFETY: the queue lock keeps each request alive until removal.
            let req = unsafe { &*(head as *const Req) };
            if req.loader || req.bg || req.waiter_class == makepad_cpu_budget::BACKGROUND {
                let left = req.passes.get().unwrap_or_else(|| lanes.iter().map(|&c| q.lanes[c as usize].len()).sum());
                if left > 0 {
                    for &c in lanes {
                        let lane = &mut q.lanes[c as usize];
                        if let Some(i) = lane.iter().position(|&r| {
                            // SAFETY: Q is held here too.
                            let r = unsafe { &*(r as *const Req) };
                            !r.loader && !r.bg && r.waited && !r.probe && r.waiter_class != makepad_cpu_budget::BACKGROUND
                        }) {
                            req.passes.set(Some(left - 1));
                            let r = lane.remove(i).unwrap();
                            dequeued(c as usize, r);
                            return Some(r);
                        }
                    }
                }
            }
        }
    }
    // the owner's own next step (Req::own_ahead) at the head of the program lane: the publishes
    // that were queued when it was posted go first, one per pick (a job's request still first)
    if only == 0 && mode == Mode::Top && q.lanes[Class::Job as usize].is_empty() && !q.lanes[Class::Publish as usize].is_empty() {
        if let Some(&h) = q.lanes[Class::Program as usize].front() {
            let ahead = unsafe { &(*(h as *const Req)).own_ahead };
            if ahead.get() > 0 {
                ahead.set(ahead.get() - 1);
                let r = q.lanes[Class::Publish as usize].pop_front().unwrap();
                dequeued(Class::Publish as usize, r);
                return Some(r);
            }
        }
    }
    for c in SERVICE_ORDER {
        // A pause or exit may have held back other program requests.
        if c == Class::Background as usize && program_waiting() { break; }
        // a pump serves only what the awaited thread may be waiting for: a job's request, a
        // publish. Never a program thread's request: it opens builds of its own on top of the
        // request that pumps -- which holds its own state open meanwhile (a game hung
        // on a speculative build served inside a main-thread request's pump, 2026-10-21; builds
        // are no publishes since rule I-PUB)
        if mode == Mode::Pump && !CLASS_OF[c].keeps_job() {
            continue;
        }
        let lane = &mut q.lanes[c];
        // a pause serves every request that keeps its job running (Class::keeps_job)
        let held_back = c >= Class::Program as usize && !(pause && CLASS_OF[c].keeps_job());
        let at = if only != 0 && held_back {
            lane.iter().position(|r| {
                let from = unsafe { (*(*r as *const Req)).from };
                from == only || from == helper && helper != 0
            })
        } else if lane.is_empty() {
            None
        } else {
            Some(0)
        };
        if let Some(i) = at {
            let r = lane.remove(i).unwrap();
            dequeued(c, r);
            return Some(r);
        }
    }
    None
}

/// Requests the owner has begun serving (a reader that saw no new one knows no unit state moved:
/// run.rs flush_errors).
pub static SERVED: AtomicU64 = AtomicU64::new(0);

/// The main thread's requests served ahead of other queued requests (pick's main-first rule):
/// what a waiting request was passed over by (diagnostics)
pub static MAIN_AHEAD: AtomicU64 = AtomicU64::new(0);

/// Requests queued in `class`'s lane now (diagnostics).
pub fn queued_in(class: Class) -> usize {
    Q.lock().unwrap_or_else(|e| e.into_inner()).lanes[class as usize].len()
}

/// `void`: posted tasks go unrun (`Queue::void`, as the request was picked).
fn serve(r: usize, void: bool) {
    let req = unsafe { &*(r as *const Req) };
    SERVED.fetch_add(1, Ordering::Relaxed);
    // served inside a pump, the owner runs: its row stops naming the pump's runner meanwhile (the
    // requester's row names the owner; the two read as a cycle)
    let _running = crate::waits::running();
    req.state.store(RUNNING, Ordering::Release);
    let was_serving = OWNER_SERVING.swap(true, Ordering::Relaxed);
    let t0 = crate::jit::wall_ns();
    if req.t_push != 0 {
        MAIN_ACC[2].fetch_add(t0.saturating_sub(req.t_push), Ordering::Relaxed);
    }
    if req.t_push != 0 || req.t_main != 0 {
        req.t_serve.store(t0.max(1), Ordering::Relaxed);
    }
    let job_context = crate::pool::enter_job(req.job.clone());
    let prev_ctx = unsafe { crate::query::swap_context(req.ctx) };
    let prev = SERVING.with(|s| s.replace((req.class, req.from)));
    let prev_bg = SERVING_BG.with(|b| b.replace(req.bg));
    let prev_req = SERVING_REQ.with(|q| q.replace(r));
    if req.class == Class::Job && req.bg {
        PURE_BAILS[PURE_BG_JOB].fetch_add(1, Ordering::Relaxed);
    }
    let prev_now = (NOW_CLASS.swap(req.class as u8, Ordering::Relaxed), NOW_FROM.swap(req.from, Ordering::Relaxed));
    let prev_site = NOW_SITE.swap(req.site as *const std::panic::Location<'static> as *mut _, Ordering::Relaxed);
    let prev_t0 = NOW_T0.swap(t0.max(1), Ordering::Relaxed);
    DEPTH.with(|d| d.set(d.get() + 1));
    let frame = crate::jit::frame_enter(req.rec);
    let prev_pumped = PUMPED.with(|p| p.replace(0));
    if req.waited {
        OPEN_FOR.with(|o| o.borrow_mut().push(req.from));
    }
    // makepad inspect's timeline: the owner's service of this request is a span
    let traced = crate::inspect::timeline::recording();
    if traced {
        crate::inspect::timeline::push(crate::inspect::timeline::Kind::SpanBegin, SERVE_NAMES[req.class as usize], req.from, crate::inspect::pstream::SITE | (req.site as *const std::panic::Location<'static> as u64));
    }
    // (a run's end voided the posted tasks: this one goes unrun, `void_posts`)
    let res = if !req.waited && void {
        Ok(())
    } else {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { (*req.run)() }))
    };
    let busy = crate::jit::frame_leave(frame);
    if req.waited {
        OPEN_FOR.with(|o| o.borrow_mut().pop());
    }
    if traced {
        crate::inspect::timeline::push(crate::inspect::timeline::Kind::SpanEnd, SERVE_NAMES[req.class as usize], req.from, 0);
    }
    // a compile the request's code reached was cancelled and nothing cancelled the request yet:
    // its result is not used
    let res = match res {
        Ok(()) if busy => Err(Box::new(crate::preempt::OwnerBusy) as Box<dyn Any + Send>),
        r => r,
    };
    // RELAX_OWNER_TRACE: a request's panic, with where it happened on the owner (the compiler's
    // panic hook is silent there; the requester resumes it)
    if let Err(p) = &res {
        if std::env::var_os("RELAX_OWNER_TRACE").is_some() {
            let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "(cancellation)".to_string());
            eprintln!("relax owner: a {:?} request of thread `{}` panicked on the owner: {}{}", req.class, crate::os::thread::name(req.from), msg, crate::jit::take_ice_location());
        }
    }
    DEPTH.with(|d| d.set(d.get() - 1));
    NOW_CLASS.store(prev_now.0, Ordering::Relaxed);
    NOW_FROM.store(prev_now.1, Ordering::Relaxed);
    NOW_SITE.store(prev_site, Ordering::Relaxed);
    NOW_T0.store(prev_t0, Ordering::Relaxed);
    SERVING.with(|s| s.set(prev));
    SERVING_BG.with(|b| b.set(prev_bg));
    SERVING_REQ.with(|q| q.set(prev_req));
    unsafe { crate::query::swap_context(prev_ctx) };
    OWNER_SERVING.store(was_serving, Ordering::Relaxed);
    let t1 = crate::jit::wall_ns();
    BUSY_NS[req.class as usize].fetch_add(t1.saturating_sub(t0), Ordering::Relaxed);
    let row = site_acc(req.site, req.class);
    row.acc[SITE_REQS].fetch_add(1, Ordering::Relaxed);
    row.acc[SITE_NS].fetch_add(t1.saturating_sub(t0), Ordering::Relaxed);
    if t1.saturating_sub(t0) >= 1_000_000 {
        row.acc[SITE_LONG_N].fetch_add(1, Ordering::Relaxed);
    }
    row.acc[SITE_MAX_NS].fetch_max(t1.saturating_sub(t0), Ordering::Relaxed);
    row.acc[SITE_HIST + hold_bucket(t1.saturating_sub(t0))].fetch_add(1, Ordering::Relaxed);
    let pumped = PUMPED.with(|p| p.replace(prev_pumped));
    if pumped != 0 {
        row.acc[SITE_PUMP_NS].fetch_add(pumped, Ordering::Relaxed);
    }
    note_served(req.class, req.from, req.site, t0, t1);
    crate::postframe::owner_served(req.class as usize, req.site, req.from, t0, t1, FOREGROUND.load(Ordering::Relaxed));
    // the process is ending on another thread: this request is never answered (its requester
    // waits until the process is gone)
    if res.as_ref().is_err_and(|p| p.is::<ExitParked>()) {
        return;
    }
    drop(job_context);
    match req.waited {
        true => {
            if let Err(p) = res {
                req.panic_at.set(crate::lifeline::panic_at_raw());
                req.panic.set(Some(p));
            }
            if traced {
                // the edge that ends the requester's wait
                crate::inspect::timeline::push(crate::inspect::timeline::Kind::Served, "", req.from, 0);
            }
            if req.t_push != 0 {
                req.t_done.store(crate::jit::wall_ns(), Ordering::Relaxed);
            }
            req.state.store(DONE, Ordering::Release);
            {
                let mut done = req.done.lock().unwrap_or_else(|e| e.into_inner());
                *done = true;
                req.wake.notify_one();
            }
            // the last touch: after this store the requester may return and `req` is gone
            req.state.store(RELEASED, Ordering::Release);
        }
        false => unsafe {
            drop(Box::from_raw(req.run));
            drop(Box::from_raw(r as *mut Req));
            if let Err(p) = res {
                if !crate::preempt::is_cancelled(&*p) {
                    let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default();
                    eprintln!("relax: a posted compiler task panicked: {}", msg);
                }
            }
        },
    }
}

fn owner_loop() {
    calibrate();
    let tid = me();
    let mut main_last = false;
    loop {
        // idle: a short spin catches the next request of a burst without a sleep and wake (a wait of
        // makepad inspect's timeline, as the sleep below)
        let spin = crate::inspect::timeline::wait("idle", &WAKE as *const Condvar as u64);
        for _ in 0..spin_iters(if main_last { OWNER_MAIN_SPIN_US } else { OWNER_SPIN_US }) {
            if QUEUED_N.load(Ordering::Relaxed) != 0 || FORK.load(Ordering::Relaxed) == 1 {
                break;
            }
            std::hint::spin_loop();
        }
        drop(spin);
        let (r, void, _role) = {
            let mut q = Q.lock().unwrap_or_else(|e| e.into_inner());
            let mut role = None;
            loop {
                role.get_or_insert_with(|| {
                    let taken = ROLE.compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst);
                    debug_assert!(taken.is_ok(), "only the owner takes the role");
                    RoleGuard
                });
                // a fork: parked here, between two requests (no request's state half done)
                if FORK.load(Ordering::SeqCst) == 1 {
                    drop(q);
                    FORK.store(2, Ordering::SeqCst);
                    while FORK.load(Ordering::SeqCst) == 2 {
                        std::thread::park();
                    }
                    q = Q.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                if let Some(r) = pick(&mut q, Mode::Top) {
                    break (r, q.void, role);
                }
                drop(role.take());
                if STOP.load(Ordering::SeqCst) {
                    return;
                }
                OWNER_ASLEEP.store(true, Ordering::SeqCst);
                crate::zone_alloc::compiler_hand_back_idle();
                // a wait of makepad inspect's timeline, ended by the thread that posts the next
                // request (push): unrecorded, a frame's critical path counted the owner's idle
                // time before a UI request as the owner running
                let _idle = crate::inspect::timeline::wait("idle", &WAKE as *const Condvar as u64);
                q = WAKE.wait(q).unwrap_or_else(|e| e.into_inner());
                drop(_idle);
                OWNER_ASLEEP.store(false, Ordering::SeqCst);
            }
        };
        #[cfg(test)]
        {
            let hook = {
                let mut picked = PICKED_TEST.lock().unwrap_or_else(|e| e.into_inner());
                picked.take_if(|(tid, _)| *tid == unsafe { (*(r as *const Req)).from })
            };
            if let Some((_, hook)) = hook {
                hook();
            }
        }
        main_last = from_ui(r);
        serve(r, void);
        crate::lifeline::beat();
        // between top-level requests: the vtables made for real-time trait-object types
        // (a panic in either is printed by the panic hook: the owner is not serving a request).
        // Own work: a request one of their waits serves is nested (a build they opened is lower
        // on the owner's stack: that request is cancelled and posted again, as inside a request)
        let frame = crate::jit::frame_enter(std::ptr::null());
        OWN_WORK.with(|w| w.set(true));
        OWN_NOW.store(1, Ordering::Relaxed);
        if std::panic::catch_unwind(crate::jit::realtime_drain).is_err() {
            eprintln!("relax: the owner's real-time vtable drain panicked ({}); the owner goes on", crate::lifeline::panic_at());
        }
        // ... and the constants background builds' fronts found unevaluated
        OWN_NOW.store(2, Ordering::Relaxed);
        if std::panic::catch_unwind(crate::jit::const_drain).is_err() {
            eprintln!("relax: the owner's constant drain panicked ({}); the owner goes on", crate::lifeline::panic_at());
        }
        // ... and the O3 builds that left a candidate out for what the drain makes
        OWN_NOW.store(3, Ordering::Relaxed);
        let _ = crate::jit::left_out_drain();
        OWN_NOW.store(0, Ordering::Relaxed);
        #[cfg(test)]
        {
            let work = OWN_WORK_TEST.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(work) = work {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
            }
        }
        OWN_WORK.with(|w| w.set(false));
        crate::jit::frame_leave(frame);
    }
}

/// The owner waits for `done`, serving meanwhile what may be holding it up: Job and Finish
/// requests (a type check's constant, a back end's finish). On another thread it waits
/// plainly. `done` only reads state or takes leaf locks.
#[track_caller]
pub fn pump_wait(done: &dyn Fn() -> bool) {
    pump_wait_for(0, done)
}

/// `pump_wait` for a wait on thread `runner` (0: unknown), as the wait registry records it.
#[track_caller]
pub(crate) fn pump_wait_for(runner: u64, done: &dyn Fn() -> bool) {
    pump_wait_at(std::panic::Location::caller(), (crate::waits::Kind::Pump, 0, "pump"), runner, done, &|| false)
}

/// `pump_wait_for` a slot's build: the wait registry names the slot and its fn.
#[track_caller]
pub(crate) fn pump_wait_build(slot: u32, name: &'static str, runner: u64, done: &dyn Fn() -> bool) {
    pump_wait_at(std::panic::Location::caller(), (crate::waits::Kind::Build, slot as u64, name), runner, done, &|| false)
}

/// `pump_wait_for`, which also gives up (`blocked`: the owner's own stack holds the wait up) at its
/// start and whenever it found nothing to serve.
fn pump_wait_at(site: &'static std::panic::Location<'static>, row: (crate::waits::Kind, u64, &'static str), runner: u64, done: &dyn Fn() -> bool, blocked: &dyn Fn() -> bool) {
    if done() {
        return;
    }
    assert_no_leaf("a wait that serves the owner's requests");
    forbid_in_publish("a wait", u32::MAX);
    let _w = crate::waits::begin(row.0, row.1, runner, row.2);
    if !is_owner() || CHILD.load(Ordering::Relaxed) {
        // a job waiting for another thread is not running meanwhile (jit::job_sleep's reason)
        let _idle = (!CHILD.load(Ordering::Relaxed)).then(crate::jit::JobIdle::enter);
        let _budget = (!CHILD.load(Ordering::Relaxed)).then(crate::pool::suspend);
        let t0 = std::time::Instant::now();
        while !done() {
            if CHILD.load(Ordering::Relaxed) && t0.elapsed().as_secs() >= 10 {
                eprintln!("relax: forked child waited 10 s for work of a thread of the parent -- exiting");
                crate::os::thread::exit_now(134);
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        return;
    }
    // the wait's time, by its site and the request's (`makepad inspect <pid> owner`: pumps)
    struct Pumping { site: &'static std::panic::Location<'static>, t0: u64, serving: u64 }
    impl Drop for Pumping {
        fn drop(&mut self) {
            let ns = crate::jit::wall_ns().saturating_sub(self.t0);
            PUMPED.with(|p| p.set(p.get() + ns));
            let row = pump_acc(self.site, NOW_SITE.load(Ordering::Relaxed));
            row.acc[0].fetch_add(1, Ordering::Relaxed);
            row.acc[1].fetch_add(ns, Ordering::Relaxed);
            row.acc[2].fetch_add(self.serving, Ordering::Relaxed);
            row.acc[3].fetch_max(ns, Ordering::Relaxed);
        }
    }
    let mut pumping = Pumping { site, t0: crate::jit::wall_ns(), serving: 0 };
    loop {
        if done() {
            return;
        }
        if blocked() {
            stack_blocked();
        }
        let r = {
            let mut q = Q.lock().unwrap_or_else(|e| e.into_inner());
            match pick(&mut q, Mode::Pump) {
                Some(r) => Some((r, q.void)),
                None => {
                    // a latch completing or a request arriving wakes it; the timeout bounds a
                    // condition nothing announces (an in-flight flag cleared by a Finish)
                    OWNER_ASLEEP.store(true, Ordering::SeqCst);
                    let _ = WAKE.wait_timeout(q, std::time::Duration::from_millis(1));
                    OWNER_ASLEEP.store(false, Ordering::SeqCst);
                    None
                }
            }
        };
        if let Some((r, void)) = r {
            let t = crate::jit::wall_ns();
            serve(r, void);
            pumping.serving += crate::jit::wall_ns().saturating_sub(t);
        }
    }
}

/// The query engine's wait for a query another thread runs (or, nested, a lower frame of this
/// one): on the owner a pump; a query running lower on the owner's own stack cannot finish
/// before this request does, so a nested request is cancelled instead.
///
/// The same holds for a query whose runner waits for a request open on the owner's stack, directly
/// or through the queries it waits for in turn (`stack_blocks`): served nested inside an earlier
/// request's wait, a type check's constant (a Job) waited for a constant an ahead checker ran, whose
/// own constant request was that earlier request (a slicer crate's tests with the dependency check
/// beside them hung 650 s, 2026-11-03).
///
/// That chain is the nested request's alone. It is read from the wait registry, whose rows lag: a
/// waiter whose query finished keeps its row until it runs again, so a runner that is about to go
/// on can look as if it waited for the owner. Served nested, a chain read wrongly costs a retry.
/// Outermost there is nothing lower to cancel and nothing the query engine does not see (the
/// requester's queries are the request's context: a cycle through them is the engine's cycle
/// error), so there only the owner's own query is a cycle; a chain is waited out (four large app cold starts,
/// synth and arm-lab starts at once stopped on an internal compiler error, 2026-11-03).
fn pump_latch(runner: u64, done: &dyn Fn() -> bool) {
    if runner == 0 {
        return pump_wait_for(runner, done);
    }
    let owner = OWNER_TID.load(Ordering::Relaxed);
    pump_wait_at(std::panic::Location::caller(), (crate::waits::Kind::Pump, 0, "pump"), runner, done, &|| runner == owner || nested() && stack_blocks(runner));
}

/// Whether thread `t` cannot go on before a request open on the owner's stack ends: it is the owner
/// (a query run lower on its stack), it waits for one of those requests, or it waits for a query or
/// build of a thread that cannot (the wait registry's chain, a few hops).
fn stack_blocks(mut t: u64) -> bool {
    let owner = OWNER_TID.load(Ordering::Relaxed);
    for _ in 0..8 {
        if t == owner || OPEN_FOR.with(|o| o.borrow().contains(&t)) {
            return true;
        }
        match crate::waits::of(t) {
            Some(w) if matches!(w.kind, crate::waits::Kind::Query | crate::waits::Kind::Build) && w.holder != 0 => t = w.holder,
            _ => return false,
        }
    }
    false
}

/// A wait the owner's own stack holds up: a request served nested is cancelled (its requester
/// posts it again once the earlier request has ended); the outermost one is a cycle.
fn stack_blocked() -> ! {
    if nested() {
        std::panic::resume_unwind(Box::new(crate::preempt::OwnerBusy));
    }
    let (class, from) = serving();
    panic!("relax: a query waits for itself on the compiler's owner thread (a query cycle the engine did not see; serving a {} request of {}, own work {})",
        CLASS_NAMES[class as usize], crate::os::thread::name(from), OWN_WORK.with(|w| w.get()));
}

/// The request being served is a lazy compile front that may give the owner back
/// (`call_or_yield`), outermost on the owner, and program requests queue behind it: rather than
/// wait for a build another thread runs, it gives the owner back (`yield_for_build`). (A live
/// session's landing checks waited 374-583 ms behind an app thread's front that waited there for
/// its callees' back ends, 2026-11-04.)
pub fn may_yield() -> bool {
    is_owner() && !nested() && demand_waiting() && with_serving(|r| r.yields).unwrap_or(false)
}

/// The owner serves a request whose requester holds a front read: a front write for it would
/// wait for that read, and the read for this request.
pub(crate) fn serving_reader() -> bool {
    is_owner() && with_serving(|r| r.reader).unwrap_or(false)
}

/// `f` on the request the owner serves now (None: none).
fn with_serving<T>(f: impl FnOnce(&Req) -> T) -> Option<T> {
    let r = SERVING_REQ.with(|q| q.get());
    // SAFETY: a request outlives its service (its requester waits until Done)
    (r != 0).then(|| f(unsafe { &*(r as *const Req) }))
}

/// Ends the front being served (`may_yield`) as a request the owner cannot serve yet is ended
/// (OwnerBusy: the builds it opened are closed); its requester waits off the owner until `build` has
/// ended, then asks again.
pub(crate) fn yield_for_build(build: crate::jit::Yielded) -> ! {
    with_serving(|r| r.yielded.set(Some(build)));
    std::panic::resume_unwind(Box::new(crate::preempt::OwnerBusy))
}

/// This process is a forked child on its way to exec (no other thread survived: a lock they held
/// stays held).
pub(crate) fn in_fork_child() -> bool {
    CHILD.load(Ordering::Relaxed)
}

/// The calling thread's budget class (one that set none: Visible, the class of work someone sees).
fn thread_class() -> u8 {
    makepad_cpu_budget::thread_class().unwrap_or(makepad_cpu_budget::VISIBLE)
}

/// The class a job runs at while the work on this thread waits for it: the main thread's wait is
/// Interactive, on the owner the requester's class counts. Never Background: a Background job that
/// waits may have a program thread waiting for it by now, whose class came after this wait began.
pub(crate) fn waiter_class() -> u8 {
    if foreground_thread() {
        return makepad_cpu_budget::INTERACTIVE;
    }
    with_serving(|r| r.waiter_class).unwrap_or_else(thread_class).min(makepad_cpu_budget::VISIBLE)
}

/// A request served nested cannot do what only the owner's earlier request may finish (a load,
/// a front write, waiting for a back end): it is cancelled and posted again later.
pub fn busy_if_nested() {
    if is_owner() && nested() {
        std::panic::resume_unwind(Box::new(crate::preempt::OwnerBusy));
    }
}

/// Wakes a pumping owner (a query latch it may wait for completed).
pub fn wake() {
    if CHILD.load(Ordering::Relaxed) || !STARTED.is_completed() {
        return;
    }
    let _q = Q.lock().unwrap_or_else(|e| e.into_inner());
    WAKE.notify_one();
}

/// The process is ending on this thread: from now on the owner serves only its requests and its
/// exit helper's (and Job / Finish ones); other threads' requests stay queued until the process
/// is gone.
pub fn begin_exit() {
    begin_exit_for(me());
}

pub fn begin_exit_for(tid: u64) {
    let _ = EXIT_TID.compare_exchange(0, tid, Ordering::AcqRel, Ordering::Acquire);
    wake();
}

/// The run's summary is done and the process stays (`run_end`): every request is served again, and
/// the run's threads waiting on one can end.
pub(crate) fn end_exit() {
    EXIT_TID.store(0, Ordering::Release);
    EXIT_HELPER.store(0, Ordering::Release);
    wake();
}

/// This thread works for the exiting one (run.rs's exit worker): its requests are served too.
pub fn exit_helper() {
    EXIT_HELPER.store(me(), Ordering::Release);
}

/// The thread ending the process (0: none).
pub fn exit_tid() -> u64 {
    EXIT_TID.load(Ordering::Acquire)
}

pub(crate) fn exit_active() -> bool { EXIT_TID.load(Ordering::Acquire) != 0 }

/// The request being served is the exit's (the exiting thread's or its helper's).
pub fn serving_exit() -> bool {
    let from = serving().1;
    from == EXIT_TID.load(Ordering::Acquire) || from != 0 && from == EXIT_HELPER.load(Ordering::Acquire)
}

/// The unwind payload of a request left unanswered because the process is ending.
pub struct ExitParked;

/// Ends the request being served without an answer: the process is ending on another thread.
pub fn park_for_exit() -> ! {
    std::panic::resume_unwind(Box::new(ExitParked))
}

/// The role is held and the owner is not known to be serving `tid`'s request. This includes
/// the gap from pick to serve and the owner's own work between requests.
pub fn busy_for_other(tid: u64) -> bool {
    ROLE.load(Ordering::SeqCst) != 0 && !(NOW_CLASS.load(Ordering::SeqCst) != u8::MAX && NOW_FROM.load(Ordering::SeqCst) == tid)
}

/// The allocator swap ended: the owner serves everyone again.
pub fn resume() {
    wake();
}

// ------------------------------------------------------------ fork

/// fork() in a program run by Relax: the owner is parked between two requests across the fork
/// (holding no lock), so the child -- which has no owner thread -- finds the units consistent
/// and runs every request on its one thread. 0: no fork, 1: asked, 2: owner parked, 3: released.
static FORK: AtomicU8 = AtomicU8::new(0);

/// One fork at a time (two threads forking at once would release each other's parked owner).
static FORKING: AtomicBool = AtomicBool::new(false);

pub fn fork_prepare() {
    if is_owner() || CHILD.load(Ordering::Relaxed) || !STARTED.is_completed() {
        return;
    }
    while FORKING.swap(true, Ordering::SeqCst) {
        std::thread::yield_now();
    }
    FORK.store(1, Ordering::SeqCst);
    wake();
    while FORK.load(Ordering::SeqCst) != 2 {
        std::thread::yield_now();
    }
}

pub fn fork_parent() {
    if FORK.load(Ordering::SeqCst) != 2 || CHILD.load(Ordering::Relaxed) {
        return;
    }
    FORK.store(3, Ordering::SeqCst);
    if let Some(t) = OWNER_THREAD.get() {
        t.unpark();
    }
    FORKING.store(false, Ordering::SeqCst);
}

pub fn fork_child() {
    // The parked owner stayed in the parent. The child serves inline and never takes its role.
    ROLE.store(0, Ordering::SeqCst);
    CHILD.store(true, Ordering::SeqCst);
    FORKING.store(false, Ordering::SeqCst);
    IS_OWNER.with(|o| o.set(true));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_waits_for_every_other_owner_lane() {
        isolated_test!(background_waits_for_every_other_owner_lane);
        use Class::*;
        // The abort reporter's warm-up may also have queued its Job probe.
        let check = || {
            let q = Q.lock().unwrap();
            let n = q.lanes[..Background as usize].iter().map(VecDeque::len).sum::<usize>();
            assert_eq!(PRIORITY_QUEUED.load(Ordering::Relaxed) as usize, n);
            assert_eq!(program_waiting(), n != 0);
        };
        let (send, received) = std::sync::mpsc::channel();
        call(Program, || {
            for class in [Background, Program, Publish, Job] {
                let send = send.clone();
                post_queued(class, move || send.send(serving().0).unwrap());
                check();
            }
            assert_eq!(queued_in(Background), 1);
        });
        // A final request in the same FIFO fences the posted closures.
        call(Background, check);
        assert_eq!(received.try_iter().collect::<Vec<_>>(), [Job, Program, Publish, Background]);
    }

    #[test]
    fn prewarm_workers_yield_program_work_but_keep_pump_dependencies() {
        isolated_test!(prewarm_workers_yield_program_work_but_keep_pump_dependencies);
        for name in ["jit-o3-prewarm", "o3-baseline", "run-o3-base-1", "pool-1", "run-jit-1"] {
            std::thread::Builder::new().name(name.into()).spawn(move || {
                assert!(background_thread(), "{name}");
                assert!(!foreground_thread());
                for (asked, expected) in [(Class::Program, Class::Background), (Class::Job, Class::Job), (Class::Publish, Class::Publish)] {
                    let served = call(asked, || (serving().0, SERVING_BG.with(Cell::get)));
                    assert_eq!(served, (expected, true), "{name}");
                }
                if name == "run-jit-1" {
                    let job = crate::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "test");
                    assert_eq!(call(Class::Program, || serving().0), Class::Background);
                    job.control().reclass(makepad_cpu_budget::INTERACTIVE);
                    assert_eq!(call(Class::Program, || serving().0), Class::Program);
                }
            }).unwrap().join().unwrap();
        }
    }

    #[test]
    fn a_domain_publish_passes_an_ordinary_program_request() {
        isolated_test!(a_domain_publish_passes_an_ordinary_program_request);
        let (send, received) = std::sync::mpsc::channel();
        call(Class::Program, || {
            let first = send.clone();
            post_queued(Class::Program, move || first.send(serving().0).unwrap());
            std::thread::Builder::new().name("domain-main".into()).spawn(move || {
                crate::domain::register_boot("fixture", 0x7100_0000);
                assert_ne!(me(), crate::jit::MAIN_TID.load(Ordering::Relaxed));
                assert!(foreground_thread());
                post_queued(Class::Publish, move || send.send(serving().0).unwrap());
            }).unwrap().join().unwrap();
            assert!(main_waiting());
        });
        call(Class::Background, || assert!(!main_waiting()));
        assert_eq!(received.try_iter().collect::<Vec<_>>(), [Class::Publish, Class::Program]);
    }

    /// A game's hang (2026-10-21): the owner, serving a main-thread request, pumped
    /// inside it (a query latch) and took a queued background request -- a speculative build --
    /// which reached the slot lock the outer request held. A pump serves Job and Publish requests
    /// only; a program thread's request waits for the top of the owner loop.
    #[test]
    fn a_pump_serves_jobs_but_no_program_request() {
        isolated_test!(a_pump_serves_jobs_but_no_program_request);
        static APP_RAN: AtomicBool = AtomicBool::new(false);
        static JOB_RAN: AtomicBool = AtomicBool::new(false);
        call(Class::Program, || {
            assert!(is_owner());
            post_queued(Class::Program, || APP_RAN.store(true, Ordering::SeqCst));
            // the job comes only once the pump has looked at the queue and gone to sleep
            let job = std::thread::spawn(|| {
                while !OWNER_ASLEEP.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                call(Class::Job, || JOB_RAN.store(true, Ordering::SeqCst));
            });
            pump_wait(&|| JOB_RAN.load(Ordering::SeqCst));
            assert!(!APP_RAN.load(Ordering::SeqCst), "a program request was served inside a pump");
            job.join().unwrap();
        });
        // the owner's top loop serves it once the request ended
        call(Class::Program, || {});
        assert!(APP_RAN.load(Ordering::SeqCst));
    }

    /// Long work on the owner (the cache's mid-run writes, the settle rebuild) asks
    /// `request_waiting` between its sections and gives the owner back when it says yes. A Job a
    /// thread waits for counts: a startup write held the owner 4.7 s with a back end's Job queued,
    /// since it stopped only for program requests. A posted Job, a background thread's publish
    /// and a probe of a free owner do not: they wait for the work to end, or are withdrawn. (The
    /// abort reporter's warm-up is such a probe: started late on a loaded machine, it reached the
    /// owner during the work, counted as a waited Job and stopped it; stopped before the posted
    /// Job and the publish queued, the test waited for a queue that never filled.) Every wait of
    /// the test ends on an event: work that ends early fails it, and work that runs on 1000
    /// sections with the waited Job queued is stopped and fails it, so it never hangs.
    #[test]
    fn long_owner_work_gives_way_to_a_waited_job() {
        isolated_test!(long_owner_work_gives_way_to_a_waited_job);
        static RUNNING: AtomicBool = AtomicBool::new(false);
        static SECTIONS: AtomicU32 = AtomicU32::new(0);
        static POSTED_RAN: AtomicBool = AtomicBool::new(false);
        static GIVE_UP: AtomicBool = AtomicBool::new(false);
        // the long work: sections until a request waits (or the test gives up on it); then the
        // sections it ran, whether a program request waited, and whether a waited Job was counted
        let work = std::thread::spawn(|| {
            call(Class::Program, || {
                RUNNING.store(true, Ordering::SeqCst);
                while !request_waiting() && !GIVE_UP.load(Ordering::SeqCst) {
                    SECTIONS.fetch_add(1, Ordering::SeqCst);
                    std::thread::yield_now();
                }
                assert!(program_waiting(), "the queued Job must block the background lane");
                (SECTIONS.load(Ordering::SeqCst), demand_waiting(), JOBS_WAITING.load(Ordering::SeqCst) > 0)
            })
        });
        while !RUNNING.load(Ordering::SeqCst) {
            assert!(!work.is_finished(), "the long work ended before it ran");
            std::thread::yield_now();
        }
        // a probe of a free owner is withdrawn, and the work goes on
        let probe = std::thread::spawn(|| call_within(Class::Job, 0, || ()).is_some()).join().unwrap();
        assert!(!probe, "a probe of the busy owner was served");
        let probed_at = SECTIONS.load(Ordering::SeqCst);
        while SECTIONS.load(Ordering::SeqCst) < probed_at + 3 {
            assert!(!work.is_finished(), "the long work stopped for a probe of a free owner");
            std::thread::yield_now();
        }
        post(Class::Job, || POSTED_RAN.store(true, Ordering::SeqCst));
        let publisher = std::thread::Builder::new().name("run-test-pub".into()).spawn(|| call(Class::Publish, || ())).unwrap();
        while QUEUED_N.load(Ordering::SeqCst) < 2 {
            assert!(!work.is_finished(), "the long work stopped before the posted Job and the publish were queued");
            std::thread::yield_now();
        }
        // with both queued the work runs more sections
        let queued_at = SECTIONS.load(Ordering::SeqCst);
        while SECTIONS.load(Ordering::SeqCst) < queued_at + 3 {
            assert!(!work.is_finished(), "the long work stopped for a posted Job or a background publish");
            std::thread::yield_now();
        }
        // a waited Job: the work gives way; work that runs on with it queued is stopped (whether the
        // Job counts or not). Its own request in the queue is the event: another request (the abort
        // reporter's probe) can be queued meanwhile.
        static WAITER: AtomicU64 = AtomicU64::new(0);
        let waiter = std::thread::spawn(|| {
            WAITER.store(me(), Ordering::SeqCst);
            call(Class::Job, || SECTIONS.load(Ordering::SeqCst))
        });
        let queued_from = |tid: u64| {
            let q = Q.lock().unwrap_or_else(|e| e.into_inner());
            tid != 0 && q.lanes.iter().flatten().any(|r| unsafe { (*(*r as *const Req)).from } == tid)
        };
        let mut waited_at = None;
        while !work.is_finished() {
            let sections = SECTIONS.load(Ordering::SeqCst);
            match waited_at {
                None if queued_from(WAITER.load(Ordering::SeqCst)) => waited_at = Some(sections),
                Some(at) if sections > at + 1000 => {
                    GIVE_UP.store(true, Ordering::SeqCst);
                    panic!("the long work ran {} sections with a waited Job queued: it did not give way", sections - at);
                }
                _ => {}
            }
            std::thread::yield_now();
        }
        let (stopped_at, program, job_counted) = work.join().unwrap();
        let served_at = waiter.join().unwrap();
        assert!(!program, "a program request waited: the work did not stop for the Job");
        assert!(job_counted, "the work stopped with no waited Job counted");
        assert_eq!(served_at, stopped_at, "the waited Job was served when the work gave way, with no section after");
        assert!(POSTED_RAN.load(Ordering::SeqCst), "the posted Job, queued first, ran before the waited one");
        publisher.join().unwrap();
    }

    /// The pool apps' deadlock reports (2026-11-08): the owner, pumping for a thread's work, served
    /// that thread's own request, and its wait row kept naming the thread meanwhile while the
    /// requester's named the owner: "run-owner <-> the thread", a cycle for as long as the service
    /// ran. Serving, the owner waits for nothing; the pump's row is back once the service ended.
    #[test]
    fn the_owner_serving_inside_a_pump_waits_for_nothing() {
        isolated_test!(the_owner_serving_inside_a_pump_waits_for_nothing);
        static RUNNER: AtomicU64 = AtomicU64::new(0);
        static DONE: AtomicBool = AtomicBool::new(false);
        static AFTER: AtomicBool = AtomicBool::new(false);
        // the owner's row while it served (its kind), the requester's
        static ROWS: Mutex<Option<(Option<crate::waits::Kind>, Option<crate::waits::Kind>)>> = Mutex::new(None);
        call(Class::Program, || {
            let job = std::thread::spawn(|| {
                RUNNER.store(me(), Ordering::SeqCst);
                while !OWNER_ASLEEP.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                call(Class::Job, || {
                    // the requester's row is written right after its push
                    let runner = RUNNER.load(Ordering::SeqCst);
                    let t0 = std::time::Instant::now();
                    while crate::waits::of(runner).map(|w| w.kind) != Some(crate::waits::Kind::Owner) && t0.elapsed().as_secs() < 10 {
                        std::thread::yield_now();
                    }
                    *ROWS.lock().unwrap_or_else(|e| e.into_inner()) = Some((crate::waits::of(me()).map(|w| w.kind), crate::waits::of(runner).map(|w| w.kind)));
                    DONE.store(true, Ordering::SeqCst);
                });
            });
            while RUNNER.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            let runner = RUNNER.load(Ordering::SeqCst);
            pump_wait_for(runner, &|| {
                // the first look after the service: the pump's row is back
                let done = DONE.load(Ordering::SeqCst);
                if done {
                    AFTER.store(crate::waits::of(me()).is_some_and(|w| w.kind == crate::waits::Kind::Pump && w.holder == runner), Ordering::SeqCst);
                }
                done
            });
            job.join().unwrap();
        });
        let (owner, requester) = ROWS.lock().unwrap_or_else(|e| e.into_inner()).take().expect("the Job was served");
        assert_eq!(requester, Some(crate::waits::Kind::Owner), "the requester waits for the owner");
        assert_eq!(owner, None, "the owner serving the request waits for nothing");
        assert!(AFTER.load(Ordering::SeqCst), "after the service the pump's row names the thread it waits for");
    }

    /// M55 (a crate's compute tests on the Vulkan HAL, 2026-11-03): the owner,
    /// computing the layout of `OnceLock<Result<Arc<Program>, String>>` for one request, waited in
    /// a query and served a Job there that needed the same layout. The type layer's cycle guard is
    /// per thread: the Job met the layout in progress, reported E0391 and got a zero-size one. A
    /// served request has its own computations in progress (its frame); the request below keeps
    /// its own.
    #[test]
    fn a_request_served_inside_a_wait_has_its_own_cycle_guards() {
        isolated_test!(a_request_served_inside_a_wait_has_its_own_cycle_guards);
        use relax_types::cycle::{enter, Kind};
        // 0: not served yet, 1: the layout was free for it, 2: it was refused as a cycle
        static JOB: AtomicU8 = AtomicU8::new(0);
        call(Class::Program, || {
            let _layout = enter(Kind::Layout, 7, 2).expect("nothing in progress yet");
            let job = std::thread::spawn(|| {
                while !OWNER_ASLEEP.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                call(Class::Job, || JOB.store(if enter(Kind::Layout, 7, 2).is_ok() { 1 } else { 2 }, Ordering::SeqCst));
            });
            pump_wait(&|| JOB.load(Ordering::SeqCst) != 0);
            job.join().unwrap();
            // this request's own re-entry is still a cycle
            assert!(enter(Kind::Layout, 7, 2).is_err());
        });
        assert_eq!(JOB.load(Ordering::SeqCst), 1, "the served Job was refused the layout the request below was computing");
        // and every guard ended with its request
        assert!(call(Class::Program, || enter(Kind::Layout, 7, 2).is_ok()));
    }

    /// a slicer crate's tests with the dependency check beside them (2026-11-03): an ahead
    /// checker's constant (a Job) pumped on the owner, which served a dependency check's constant
    /// (a Job) inside it; that one waited for a query the ahead checker ran -- whose runner waited for
    /// the Job lower on the owner's stack. 650 s, every thread waiting. The nested Job is cancelled
    /// (its requester sees a preemption and asks again), directly and through a thread that waits
    /// for the ahead checker's query.
    fn nested_wait_on_the_stack(via_waiter: bool) {
        static AHEAD: AtomicU64 = AtomicU64::new(0);
        static WAITER: AtomicU64 = AtomicU64::new(0);
        static OPEN: AtomicBool = AtomicBool::new(false);
        // the ahead checker's query, and the second checker's (which waits for it)
        static AHEAD_DONE: AtomicBool = AtomicBool::new(false);
        static WAITER_DONE: AtomicBool = AtomicBool::new(false);
        static CANCELLED: AtomicU32 = AtomicU32::new(0);
        static TIMED_OUT: AtomicBool = AtomicBool::new(false);
        let t0 = std::time::Instant::now();
        let late = move || t0.elapsed().as_secs() >= 5 && !TIMED_OUT.swap(true, Ordering::SeqCst) || TIMED_OUT.load(Ordering::SeqCst);
        // the ahead checker: running its query, it asks for a constant; the owner's service of it
        // waits (a pump) until the dependency check's constant came and went
        let ahead = std::thread::spawn(move || {
            AHEAD.store(me(), Ordering::SeqCst);
            call(Class::Job, || {
                OPEN.store(true, Ordering::SeqCst);
                pump_wait(&|| CANCELLED.load(Ordering::SeqCst) > 0 || late());
            });
            AHEAD_DONE.store(true, Ordering::SeqCst);
        });
        // a second checker, waiting for the ahead checker's query while it runs its own
        let waiter = via_waiter.then(|| std::thread::spawn(move || {
            while AHEAD.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            WAITER.store(me(), Ordering::SeqCst);
            {
                let _w = crate::waits::begin(crate::waits::Kind::Query, 0, AHEAD.load(Ordering::SeqCst), "query");
                while !AHEAD_DONE.load(Ordering::SeqCst) && !late() {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            }
            WAITER_DONE.store(true, Ordering::SeqCst);
        }));
        // the dependency check (the test thread): its constant needs the ahead checker's query (or
        // the second checker's); cancelled, it asks again
        while !OPEN.load(Ordering::SeqCst) || via_waiter && WAITER.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        let (runner, latch): (u64, &'static AtomicBool) = if via_waiter { (WAITER.load(Ordering::SeqCst), &WAITER_DONE) } else { (AHEAD.load(Ordering::SeqCst), &AHEAD_DONE) };
        loop {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call(Class::Job, || pump_latch(runner, &|| latch.load(Ordering::SeqCst) || late()))));
            match r {
                Ok(_) => break,
                Err(p) if crate::preempt::is_preempted(&*p) => {
                    CANCELLED.fetch_add(1, Ordering::SeqCst);
                }
                Err(p) => std::panic::resume_unwind(p),
            }
        }
        ahead.join().unwrap();
        if let Some(w) = waiter {
            w.join().unwrap();
        }
        // (no wall-clock bound: a loaded box took 1.008 s; the 5 s `late` is the hang's mark)
        assert!(!TIMED_OUT.load(Ordering::SeqCst), "the nested constant waited for a query held up by the owner's own stack");
        assert!(CANCELLED.load(Ordering::SeqCst) >= 1, "the nested constant was cancelled, not waited out");
    }

    /// The owner-wait table's rows: a wait outside every request (the owner loop draining constants)
    /// has a row of its own, found again (a row named no request site spun forever on its second use
    /// and hung the owner: a large app's cold start drew no frame).
    #[test]
    fn owner_wait_rows_outside_requests() {
        let a = std::panic::Location::caller();
        let b = between_requests();
        let x = pump_acc(a, std::ptr::null()) as *const PumpAcc;
        assert_eq!(pump_acc(a, std::ptr::null()) as *const PumpAcc, x);
        let y = pump_acc(a, b) as *const PumpAcc;
        assert_eq!(x, y, "outside a request is between_requests");
        let z = pump_acc(a, a) as *const PumpAcc;
        assert_ne!(x, z);
        unsafe { (*x).acc[0].fetch_add(1, Ordering::Relaxed) };
        let rows = pump_rows();
        assert!(rows.iter().any(|r| r.0 == a as *const _ && r.1.is_null()), "the row outside requests reads back with no request site");
    }

    #[test]
    fn a_nested_job_waiting_for_a_query_whose_runner_waits_for_the_stack_is_cancelled() {
        isolated_test!(a_nested_job_waiting_for_a_query_whose_runner_waits_for_the_stack_is_cancelled);
        nested_wait_on_the_stack(false);
    }

    #[test]
    fn a_nested_job_waiting_through_another_checker_for_the_stack_is_cancelled() {
        isolated_test!(a_nested_job_waiting_through_another_checker_for_the_stack_is_cancelled);
        nested_wait_on_the_stack(true);
    }

    /// Four cold starts at once (a large app, synth, arm-lab; 2026-11-03): the owner, serving an outermost
    /// request, waited for a query a type-check thread ran, and that thread's wait-registry row still
    /// named a query the owner (or the request's requester) had finished: the waiter had not run
    /// since its latch completed. The chain read "the runner waits for the owner's stack", an
    /// internal compiler error, where the runner went on a few ms later. Outermost, the wait is
    /// waited out; only the owner's own query is a cycle there.
    fn outermost_wait_on_a_lagging_row(names_requester: bool) {
        static RUNNER: AtomicU64 = AtomicU64::new(0);
        static ROW: AtomicBool = AtomicBool::new(false);
        static DONE: AtomicBool = AtomicBool::new(false);
        call(Class::Program, || {});
        let holder = if names_requester { me() } else { OWNER_TID.load(Ordering::SeqCst) };
        let runner = std::thread::spawn(move || {
            RUNNER.store(me(), Ordering::SeqCst);
            {
                let _w = crate::waits::begin(crate::waits::Kind::Query, 0, holder, "query");
                ROW.store(true, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            DONE.store(true, Ordering::SeqCst);
        });
        while !ROW.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        // the wait's end: whether the runner's query had ended by then
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call(Class::Program, || {
            pump_latch(RUNNER.load(Ordering::SeqCst), &|| DONE.load(Ordering::SeqCst));
            DONE.load(Ordering::SeqCst)
        })));
        runner.join().unwrap();
        let msg = r.as_ref().err().map(|p| p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default());
        assert!(r.is_ok(), "the outermost request stopped: {msg:?}");
        assert_eq!(r.ok(), Some(true), "the outermost request waited until the runner's query ended");
    }

    #[test]
    fn an_outermost_wait_through_a_row_naming_the_owner_is_waited_out() {
        isolated_test!(an_outermost_wait_through_a_row_naming_the_owner_is_waited_out);
        outermost_wait_on_a_lagging_row(false);
    }

    #[test]
    fn an_outermost_wait_through_a_row_naming_the_requester_is_waited_out() {
        isolated_test!(an_outermost_wait_through_a_row_naming_the_requester_is_waited_out);
        outermost_wait_on_a_lagging_row(true);
    }

    /// Rule I-PUB: a publish that asks the owner (or pumps) is a bug and panics; under
    /// publish_or_bail it is a bail naming the slot, and the owner serves on.
    #[test]
    fn a_publish_never_waits() {
        isolated_test!(a_publish_never_waits);
        let r = std::thread::spawn(|| publish(|| call(Class::Program, || {}))).join();
        let p = r.expect_err("a request inside a publish panics");
        let msg = p.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("inside a publish"), "{msg}");
        let b = std::thread::spawn(|| publish_or_bail(|| forbid_in_publish("front", 7))).join().unwrap();
        assert_eq!(b.err().map(|b| b.slots), Some(vec![7]));
        let b = std::thread::spawn(|| publish_or_bail(|| pump_wait(&|| false))).join().unwrap();
        assert_eq!(b.err().map(|b| (b.slots, b.what)), Some((Vec::new(), "a wait")));
        // on the owner it is the owner's own work: no guard
        assert_eq!(call(Class::Program, || publish_or_bail(|| 4).ok()), Some(4));
        assert_eq!(publish(|| 5), 5);
        assert_eq!(call(Class::Program, || 6), 6);
    }

    /// The served-request rings name what the owner served during a wait (hitch events).
    #[test]
    fn served_during_names_the_owners_requests() {
        isolated_test!(served_during_names_the_owners_requests);
        let t0 = crate::jit::wall_ns();
        call(Class::Program, || std::thread::sleep(std::time::Duration::from_millis(3)));
        let t1 = crate::jit::wall_ns();
        let s = served_during(t0, t1);
        assert!(s.contains("\"class\":\"program\"") && s.contains("owner.rs:"), "{s}");
        assert_eq!(served_during(t1 + 1_000_000_000, t1 + 2_000_000_000), "[]");
    }

    /// A thread holding a leaf lock (fn_create) that asks the owner, or pumps, is a lock-order
    /// violation: it panics instead of deadlocking.
    #[test]
    fn a_wait_under_a_leaf_lock_panics() {
        isolated_test!(a_wait_under_a_leaf_lock_panics);
        let r = std::thread::spawn(|| {
            let _leaf = Leaf::enter();
            call(Class::Program, || {});
        })
        .join();
        let p = r.expect_err("a request under a leaf lock panics");
        let msg = p.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("leaf lock"), "{msg}");
        // the owner itself, pumping under one
        let r = std::panic::catch_unwind(|| call(Class::Program, || {
            let _leaf = Leaf::enter();
            pump_wait(&|| false);
        }));
        assert!(r.is_err(), "a pump under a leaf lock panics");
        // and the guard is released by the unwind: requests work again
        assert_eq!(call(Class::Program, || 5), 5);
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&Q, Mutex::new(Queue { lanes: [const { VecDeque::new() }; CLASSES], void: false }));
    reset(&STARTED, std::sync::Once::new());
    reset(&STOP, AtomicBool::new(false));
    reset(&FOREGROUND, AtomicU32::new(0));
    reset(&PRIORITY_QUEUED, AtomicU32::new(0));
    reset(&MAIN_QUEUED, AtomicU32::new(0));
    reset(&MAIN_PUBLISH, AtomicU32::new(0));
    reset(&JOBS_WAITING, AtomicU32::new(0));
    reset(&QUEUED_N, AtomicU32::new(0));
    reset(&OWNER_ASLEEP, AtomicBool::new(false));
    reset(&OWNER_SERVING, AtomicBool::new(false));
    reset(&OWNER_TID, AtomicU64::new(0));
    reset(&ROLE, AtomicU64::new(0));
    reset(&OWNER_THREAD, std::sync::OnceLock::new());
    reset(&EXIT_TID, AtomicU64::new(0));
    reset(&EXIT_HELPER, AtomicU64::new(0));
    reset(&BUSY_NS, [const { AtomicU64::new(0) }; CLASSES]);
    reset(&MAIN_ACC, [const { AtomicU64::new(0) }; 12]);
    reset(&MAIN_WAIT_MAX, AtomicU64::new(0));
    reset(&MAIN_WAIT_BEHIND, AtomicU64::new(u64::MAX));
    reset(&NOW_T0, AtomicU64::new(0));
    reset(&OWN_NOW, AtomicU8::new(0));
    reset(&SITES, [const { SiteAcc { site: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()), class: AtomicU8::new(0), acc: [const { AtomicU64::new(0) }; SITE_FIELDS] } }; SITES_N]);
    reset(&PUMPS, [const { PumpAcc { site: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()), req: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()), acc: [const { AtomicU64::new(0) }; 4] } }; PUMPS_N]);
    reset(&MAIN_BEHIND, [const { [const { AtomicU64::new(0) }; 2] }; CLASSES + 1]);
    reset(&PURE_BAILS, [const { AtomicU64::new(0) }; PURE_N]);
    reset(&PURE_AT_PRESENT, [const { AtomicU64::new(0) }; PURE_N]);
    reset(&BAILS, [const { AtomicU64::new(0) }; 5]);
    reset(&FORK, AtomicU8::new(0));
    reset(&FORKING, AtomicBool::new(false));
}
