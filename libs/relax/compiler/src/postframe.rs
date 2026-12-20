//! Responsiveness after the first present: what the program's main (UI) thread waited for in the
//! WINDOW_NS after it -- its lazy compiles (split by where the wall time went and what the owner
//! thread was serving meanwhile), its other owner requests, real-time threads' lazy compiles -- and
//! the gaps between presented frames. A main-thread compile of STALL_LOG_NS or more and a frame
//! gap of FRAME_GAP_NS or more are logged when they happen; the window's sums once it has passed
//! (and in the run summary). Counter and HUD reads use atomics. Label writers serialize.

use crate::jit::{wall_ns, MainCompile, FIRST_PRESENT_NS};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

pub const WINDOW_NS: u64 = 10_000_000_000;

#[derive(Clone, Copy, Debug)]
pub struct HydrateHudStatus {
    pub state: crate::jit::HydrateState,
    pub permille: u16,
    pub urgent: bool,
    pub label_len: u8,
    pub label: [u8; 48],
}

// Publish into the other bank. Even a preempted writer leaves a complete
// snapshot available to the GPU worker.
static HYDRATE_WRITER: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
static HYDRATE_SEQ: AtomicU64 = AtomicU64::new(0);
static HYDRATE_WORDS: [[AtomicU64; 7]; 2] = [const { [const { AtomicU64::new(0) }; 7] }; 2];

pub(crate) fn publish_hydrate(s: crate::jit::HydrateSnapshot) {
    use std::sync::atomic::{fence, Ordering::Release};
    let _writer = HYDRATE_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let next = HYDRATE_SEQ.load(Relaxed).wrapping_add(1);
    let bank = &HYDRATE_WORDS[next as usize & 1];
    fence(Release);
    let meta = u64::from(s.state as u8) | (u64::from(s.permille) << 8)
        | (u64::from(s.urgent) << 24) | (u64::from(s.label_len) << 32);
    bank[0].store(meta, Relaxed);
    for (word, chunk) in bank[1..].iter().zip(s.label.chunks_exact(8)) {
        word.store(u64::from_le_bytes(chunk.try_into().unwrap()), Relaxed);
    }
    HYDRATE_SEQ.store(next, Release);
}

pub fn hydrate_status() -> Option<HydrateHudStatus> {
    use std::sync::atomic::{fence, Ordering::Acquire};
    loop {
        let seq = HYDRATE_SEQ.load(Acquire);
        let bank = &HYDRATE_WORDS[seq as usize & 1];
        let meta = bank[0].load(Relaxed);
        let state = crate::jit::HydrateState::from_byte(meta as u8);
        let mut label = [0; 48];
        if state != crate::jit::HydrateState::Ready {
            for (dst, word) in label.chunks_exact_mut(8).zip(&bank[1..]) {
                dst.copy_from_slice(&word.load(Relaxed).to_le_bytes());
            }
        }
        fence(Acquire);
        if HYDRATE_SEQ.load(Relaxed) == seq {
            return (state != crate::jit::HydrateState::Ready).then_some(HydrateHudStatus {
                state, permille: (meta >> 8) as u16, urgent: meta & (1 << 24) != 0,
                label_len: (meta >> 32) as u8, label,
            });
        }
    }
}
pub(crate) const STALL_LOG_NS: u64 = 5_000_000;
const FRAME_GAP_NS: u64 = 50_000_000;
/// log lines at most (stalls and gaps; the sums count every one)
const LOG_MAX: u64 = 300;

/// the main thread's compiles that began in the window: [count, wall, typeck ahead, owner queue,
/// front, back, finish, in-flight wait, count of STALL_LOG_NS or more] (ns)
static COMPILES: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
/// the main thread's owner requests in the window, its compiles' included: [count, wait ns]
static OWNER: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// real-time threads' lazy compiles in the window: [count, stall ns]
static RT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// frames presented in the window, and its gaps of FRAME_GAP_NS or more: [frames, gaps, gap ns, longest gap ns]
static GAPS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// wall ns of the main thread's compiles after the present (a frame gap's compile share)
static MAIN_COMPILE_NS: AtomicU64 = AtomicU64::new(0);
static LAST_FRAME: AtomicU64 = AtomicU64::new(0);
static LOGGED: AtomicU64 = AtomicU64::new(0);
/// the window's main-thread compiles by how they were satisfied (jit::MAIN_HOW_NAMES): count, wall ns
static HOW: [[AtomicU64; 2]; 7] = [const { [const { AtomicU64::new(0) }; 2] }; 7];
static SUMMARY_DONE: AtomicBool = AtomicBool::new(false);
/// the owner's service in the window by class (ns), and of it the requests a program thread's
/// request was queued behind when they ended (ns)
static SERVED: [AtomicU64; crate::owner::CLASSES] = [const { AtomicU64::new(0) }; crate::owner::CLASSES];
static SERVED_BLOCKING: [AtomicU64; crate::owner::CLASSES] = [const { AtomicU64::new(0) }; crate::owner::CLASSES];
/// the main thread's compiles before the first present (the cold start's critical path): [count,
/// wall, typeck ahead, owner queue, front, back, finish, in-flight wait, cpu front, cpu opt, cpu
/// codegen] (ns), and per way satisfied (jit::MAIN_HOW_NAMES) the count
static BEFORE: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];
static BEFORE_HOW: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

// ------------------------------------------------------------ readiness (the warm-up veil)

/// JIT waits open across all interactive domains. Nested and concurrent waits
/// count once each, but only their union contributes to the UI duty cycle.
static UI_WAITING: AtomicU64 = AtomicU64::new(0);
/// wall ns the UI thread's current outermost JIT wait began
static UI_WAIT_START: AtomicU64 = AtomicU64::new(0);
/// wall ns the last UI-thread JIT wait ended
static UI_WAIT_END: AtomicU64 = AtomicU64::new(0);
/// ns the UI thread spent in (outermost) JIT waits so far
static UI_WAIT_SUM: AtomicU64 = AtomicU64::new(0);
/// builds ahead (speculative / prepared) finished after the first present
pub(crate) static AHEAD_DONE: AtomicU64 = AtomicU64::new(0);

// ------------------------------------------------------------ UI blocks (the JIT ring's rule)

/// The JIT's indicator (the run's ring, the warm-up veil) shows only past a real wait: one
/// episode of the UI thread blocked on the JIT for this long. An episode is the UI thread's JIT
/// waits with no frame between them and no gap of EPISODE_GAP_NS or more between two of them (one
/// long compile, or a load's thousands of short ones back to back); its blocked time is the sum of
/// those waits, not the episode's wall span.
pub const BLOCK_SHOW_NS: u64 = 100_000_000;
const EPISODE_GAP_NS: u64 = 50_000_000;
/// ns of the current episode's ended waits; the episode reached BLOCK_SHOW_NS (counted once)
static EP_SUM: AtomicU64 = AtomicU64::new(0);
static EP_SHOWN: AtomicBool = AtomicBool::new(false);
/// after the first present, until the quit: the longest episode's blocked ns, the blocked ns of
/// all episodes, the episodes that reached BLOCK_SHOW_NS (the indicator showed), and the wall ns
/// the last of those last blocked
static EP_MAX: AtomicU64 = AtomicU64::new(0);
static EP_ALL: AtomicU64 = AtomicU64::new(0);
static EP_BLOCKS: AtomicU64 = AtomicU64::new(0);
static EP_BLOCKED_AT: AtomicU64 = AtomicU64::new(0);

/// An episode's blocked time so far is `sum` ns at `now` (counts it once it is a block).
fn episode_at(sum: u64, now: u64) {
    if crate::jit::QUIT_SEEN.load(Relaxed) {
        return;
    }
    EP_MAX.fetch_max(sum, Relaxed);
    if sum >= BLOCK_SHOW_NS {
        EP_BLOCKED_AT.store(now, Relaxed);
        if !EP_SHOWN.swap(true, Relaxed) {
            EP_BLOCKS.fetch_add(1, Relaxed);
        }
    }
}

/// The current episode ends (a frame, or a gap between two waits).
fn episode_end() {
    EP_SUM.store(0, Relaxed);
    EP_SHOWN.store(false, Relaxed);
}

/// How long the UI thread has been blocked on the JIT in its current episode (its open wait
/// included; 0 before the first present, or when the last episode has ended). Atomics only.
pub fn ui_blocked_ns() -> u64 {
    if present_ns() == 0 {
        return 0;
    }
    let now = wall_ns();
    if UI_WAITING.load(Relaxed) > 0 {
        let start = UI_WAIT_START.load(Relaxed).max(LAST_FRAME.load(Relaxed));
        return EP_SUM.load(Relaxed) + now.saturating_sub(start);
    }
    if now.saturating_sub(UI_WAIT_END.load(Relaxed)) >= EPISODE_GAP_NS {
        return 0;
    }
    EP_SUM.load(Relaxed)
}

/// The UI blocks so far after the first present: the longest episode's blocked ns, all episodes'
/// blocked ns, and the episodes of BLOCK_SHOW_NS or more (the JIT indicator showed for each).
pub fn ui_blocks() -> (u64, u64, u64) {
    (EP_MAX.load(Relaxed), EP_ALL.load(Relaxed), EP_BLOCKS.load(Relaxed))
}

pub(crate) struct UiWait;

impl Drop for UiWait {
    fn drop(&mut self) {
        ui_wait_end();
    }
}

/// A foreground compile can unwind or contain several owner requests.
pub(crate) fn ui_wait() -> UiWait {
    let wait = UiWait;
    ui_wait_begin();
    wait
}

pub(crate) fn ui_wait_begin() {
    if UI_WAITING.fetch_add(1, Relaxed) != 0 { return; }
    let now = wall_ns();
    if now.saturating_sub(UI_WAIT_END.load(Relaxed)) >= EPISODE_GAP_NS {
        episode_end();
    }
    UI_WAIT_START.store(now, Relaxed);
    crate::inspect::flightrec::ui_busy();
    let hook = UI_WAIT_HOOK.load(Relaxed);
    if !hook.is_null() && (present_ns() != 0 || hydrate_status().is_some_and(|s| s.urgent)) {
        // SAFETY: only `on_ui_wait` stores here, always a `fn()`
        unsafe { std::mem::transmute::<*mut (), fn()>(hook)() }
    }
}

static UI_WAIT_HOOK: std::sync::atomic::AtomicPtr<()> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Wake the host HUD on an outermost UI wait after the first present, or an urgent
/// hydration wait before it. The hook runs on the UI thread and must return promptly.
pub fn on_ui_wait(hook: fn()) {
    UI_WAIT_HOOK.store(hook as *mut (), Relaxed);
}
pub(crate) fn ui_wait_end() {
    let now = wall_ns();
    // Sample before releasing the last wait. The next domain can start
    // another episode immediately and replace UI_WAIT_START.
    let start = UI_WAIT_START.load(Relaxed);
    UI_WAIT_END.fetch_max(now, Relaxed);
    if UI_WAITING.fetch_sub(1, Relaxed) == 1 {
        UI_WAIT_SUM.fetch_add(now.saturating_sub(start), Relaxed);
        let fp = present_ns();
        if fp != 0 {
            // (a wait open across the first present or a frame counts from it)
            let dt = now.saturating_sub(start.max(fp).max(LAST_FRAME.load(Relaxed)));
            let sum = EP_SUM.fetch_add(dt, Relaxed) + dt;
            if !crate::jit::QUIT_SEEN.load(Relaxed) {
                EP_ALL.fetch_add(dt, Relaxed);
            }
            episode_at(sum, now);
        }
    }
}

/// How long the UI thread's open JIT wait has lasted (0: none open, or before the first present):
/// the whole UI stalls on the JIT, no frame. Atomics only.
pub fn ui_stall_ns() -> u64 {
    if present_ns() == 0 || UI_WAITING.load(Relaxed) == 0 {
        return 0;
    }
    wall_ns().saturating_sub(UI_WAIT_START.load(Relaxed))
}

/// ns since the UI thread last waited on the JIT: 0 while it waits, u64::MAX before the first
/// present. Atomics only.
pub fn ui_idle_ns() -> u64 {
    let fp = present_ns();
    if fp == 0 {
        return u64::MAX;
    }
    if UI_WAITING.load(Relaxed) > 0 {
        return 0;
    }
    wall_ns().saturating_sub(UI_WAIT_END.load(Relaxed).max(fp))
}

/// The UI thread is in a JIT block episode (the JIT ring's rule above): a wait is open, or the last
/// one ended less than EPISODE_GAP_NS ago with no frame since (a load's compiles back to back).
/// Atomics and a clock read.
pub fn ui_in_episode() -> bool {
    in_episode(UI_WAITING.load(Relaxed), UI_WAIT_END.load(Relaxed), LAST_FRAME.load(Relaxed), wall_ns())
}
fn in_episode(waiting: u64, wait_end: u64, last_frame: u64, now: u64) -> bool {
    waiting > 0 || (wait_end > last_frame && now.saturating_sub(wait_end) < EPISODE_GAP_NS)
}

/// Let main finish the burst of lazy calls that draws a frame before a background
/// loader takes the compiler front for another crate. Never require a frame for
/// progress: even a wait depending on the load gets at most one quiet interval.
pub(crate) fn yield_to_ui(served: &mut Option<u64>, cancelled: impl Fn() -> bool) {
    let start = UI_WAIT_START.load(Relaxed);
    if Some(start) == *served || !ui_in_episode() { return; }
    let until = wall_ns().saturating_add(EPISODE_GAP_NS);
    while ui_in_episode() && !cancelled() {
        *served = Some(UI_WAIT_START.load(Relaxed));
        let left = until.saturating_sub(wall_ns());
        if left == 0 { break; }
        crate::jit::job_sleep(std::time::Duration::from_nanos(left.min(1_000_000)));
    }
}

/// Functions built ahead since the first present, and those still queued or building (the
/// speculative / prepare queue).
pub fn ahead_progress() -> (u64, u64) {
    (AHEAD_DONE.load(Relaxed), crate::jit::ahead_queued() + crate::jit::ahead_running())
}

/// The JIT's work: what is queued and running now, and what it has finished so far (monotonic,
/// so two looks give the work rate). For the run's JIT ring and makepad inspect `jit`: a look,
/// not a measurement (queue counters and running slots).
#[derive(Clone, Copy, Debug, Default)]
pub struct Activity {
    /// O3 builds queued, and running now (with the slot of one)
    pub o3: u64,
    pub o3_running: u64,
    pub o3_slot: Option<u32>,
    /// O2 builds and verified O1 rebuilds queued; builds running now
    pub o2: u64,
    pub o2_running: u64,
    /// functions queued or building ahead now, and of them building
    pub ahead: u64,
    pub ahead_running: u64,
    /// the UI thread waits on the JIT now (a lazy compile, an owner request)
    pub ui_waiting: bool,
    /// ns the UI thread has spent in JIT waits so far, its open one included (monotonic: the
    /// difference between two looks over their interval is its JIT duty cycle)
    pub ui_wait_ns: u64,
    /// the settle rebuild runs
    pub settling: bool,
    /// finished so far: first compiles (lazy and ahead; of them built ahead), O2 / verified O1
    /// builds, O3 builds (installed, dropped or failed), warm-cache links
    pub compiled: u64,
    pub ahead_done: u64,
    pub o2_done: u64,
    pub o3_done: u64,
    pub linked: u64,
}

impl Activity {
    /// Work finished so far, all kinds (one unit: a function's build or link).
    pub fn finished(&self) -> u64 {
        self.compiled + self.o2_done + self.o3_done + self.linked
    }

    /// Something is being built right now.
    pub fn running(&self) -> bool {
        self.o3_running > 0 || self.o2_running > 0 || self.ahead_running > 0 || self.ui_waiting || self.settling
    }

    /// Builds waiting or running, all queues.
    pub fn pending(&self) -> u64 {
        self.ahead + self.o2 + self.o2_running + self.o3 + self.o3_running
    }

    /// Builds finished out of the queues (ahead, O2, O3): with `pending`, the queues' progress.
    pub fn queue_done(&self) -> u64 {
        self.ahead_done + self.o2_done + self.o3_done
    }

    /// First compiles a program thread asked for (lazy stubs hit), finished so far.
    pub fn demand(&self) -> u64 {
        self.compiled.saturating_sub(self.ahead_done)
    }

    /// Only background work (O2 / O3 / verified O1, the settle rebuild): nothing the program waits for.
    pub fn background(&self) -> bool {
        self.ahead == 0 && !self.ui_waiting
    }

    /// The job running now, in words ("" when none).
    pub fn current(&self) -> String {
        if self.ui_waiting {
            "UI thread compiling".into()
        } else if self.settling {
            "settle rebuild".into()
        } else if let Some(slot) = self.o3_slot {
            match crate::jit::slot_name(slot) {
                Some(n) => format!("O3 {}", short_fn(&n)),
                None => "O3 build".into(),
            }
        } else if self.ahead_running > 0 {
            "building ahead".into()
        } else if self.o2_running > 0 {
            format!("{} O2 builds", self.o2_running)
        } else {
            String::new()
        }
    }
}

/// A bounded, atomic sample for the GPU HUD. Times are nanoseconds.
#[derive(Clone, Copy)]
pub struct LiveJitSnapshot {
    pub ui_waiting: bool,
    pub ui_wait_ns: u64,
    pub ui_stall_ns: u64,
    pub owner_wait_ns: u64,
    pub installed_fns: u32,
    pub demand_compiles: u64,
    pub o3_done: u32,
    pub o3_queued: u32,
    pub o3_active: u32,
    pub o2_done: u32,
    pub o2_queued: u32,
    pub o2_active: u32,
    pub o3b_done: u32,
    pub o3b_eligible: u32,
    pub o3b_active: u8,
    pub settle_active: bool,
    pub label: [u8; 40],
    pub label_len: u8,
}

impl Default for LiveJitSnapshot {
    fn default() -> Self {
        Self {
            ui_waiting: false,
            ui_wait_ns: 0,
            ui_stall_ns: 0,
            owner_wait_ns: 0,
            installed_fns: 0,
            demand_compiles: 0,
            o3_done: 0,
            o3_queued: 0,
            o3_active: 0,
            o2_done: 0,
            o2_queued: 0,
            o2_active: 0,
            o3b_done: 0,
            o3b_eligible: 0,
            o3b_active: 0,
            settle_active: false,
            label: [0; 40],
            label_len: 0,
        }
    }
}

static LABEL_WRITER: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
static LABEL_SEQ: AtomicU64 = AtomicU64::new(0);
static LABEL_WORDS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static LABEL_TOKEN: AtomicU32 = AtomicU32::new(1);

/// Drop generics and retain the last two path segments. Measure first so the suffix
/// of a long name can be copied straight to the output, including a complete UTF-8 scalar.
fn short_fn_into(name: &str, out: &mut [u8; 40]) -> u8 {
    let (path, note) = name.split_at(name.find(" [").unwrap_or(name.len()));
    let (mut receiver, mut rest) = ("", path);
    if let Some(inner) = path.strip_prefix('<') {
        let mut depth = 1i32;
        if let Some((end, _)) = inner.char_indices().find(|&(_, ch)| {
            depth += i32::from(ch == '<') - i32::from(ch == '>');
            depth == 0
        }) {
            receiver = inner[..end].split(" as ").next().unwrap_or("").trim_start_matches('<');
            rest = &inner[end + 1..];
        }
    }
    let flat = || {
        let mut depth = 0usize;
        receiver.chars().chain(rest.chars()).filter(move |&ch| match ch {
            '<' => { depth += 1; false }
            '>' => { depth = depth.saturating_sub(1); false }
            _ => depth == 0,
        })
    };
    let (mut prev, mut last) = (0, 0);
    let mut colon = false;
    for (i, ch) in flat().enumerate() {
        if colon && ch == ':' {
            prev = last;
            last = i + 1;
            colon = false;
        } else {
            colon = ch == ':';
        }
    }
    let chars = || flat().skip(prev).chain(note.chars());
    let bytes: usize = chars().map(char::len_utf8).sum();
    let mut skip = 0;
    let mut n = 0;
    if bytes > out.len() {
        out[..2].copy_from_slice(b"..");
        n = 2;
        skip = bytes - (out.len() - n);
    }
    for ch in chars() {
        if skip > 0 {
            skip = skip.saturating_sub(ch.len_utf8());
        } else {
            n += ch.encode_utf8(&mut out[n..]).len();
        }
    }
    n as u8
}

// Word five holds the length, priority and generation in little-endian order.
// The odd sequence is held only across the atomic payload stores.
fn update_label(update: impl FnOnce([u8; 8]) -> Option<[u8; 48]>) -> bool {
    use std::sync::atomic::Ordering::{Relaxed, Release};
    let _writer = LABEL_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let seq = LABEL_SEQ.load(Relaxed);
    let bytes = update(LABEL_WORDS[5].load(Relaxed).to_le_bytes());
    if let Some(bytes) = bytes {
        LABEL_SEQ.store(seq.wrapping_add(1), Release);
        std::sync::atomic::fence(Release);
        for (word, chunk) in LABEL_WORDS.iter().zip(bytes.chunks_exact(8)) {
            word.store(u64::from_le_bytes(chunk.try_into().unwrap()), Relaxed);
        }
        LABEL_SEQ.store(seq.wrapping_add(2), Release);
    }
    bytes.is_some()
}

pub(crate) struct ActiveLabelGuard(u32);
impl ActiveLabelGuard {
    pub(crate) fn enter(prio: u8, name: &str) -> Self {
        let mut label = [0; 40];
        let len = short_fn_into(name, &mut label);
        let token = loop {
            let t = LABEL_TOKEN.fetch_add(1, Relaxed);
            if t != 0 { break t; }
        };
        let mut bytes = [0; 48];
        bytes[..40].copy_from_slice(&label);
        bytes[40] = len;
        bytes[41] = prio;
        bytes[42..46].copy_from_slice(&token.to_le_bytes());
        Self(if update_label(|old| (old[1] <= prio).then_some(bytes)) { token } else { 0 })
    }
}
impl Drop for ActiveLabelGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            update_label(|old| (old[2..6] == self.0.to_le_bytes()).then_some([0; 48]));
        }
    }
}

/// Samples counters without acquiring the owner or compile queue. If all eight label
/// reads overlap a writer, this sample has an empty label.
pub fn live_snapshot() -> LiveJitSnapshot {
    use std::sync::atomic::Ordering::Acquire;
    let (queued, active) = crate::jit::live_tier_queues();
    let (o3b_done, o3b_eligible, o3b_active) = crate::jit::o3_baseline_counts();
    let mut snap = LiveJitSnapshot {
        ui_waiting: UI_WAITING.load(Relaxed) != 0,
        ui_wait_ns: ui_wait_ns(),
        ui_stall_ns: ui_stall_ns(),
        owner_wait_ns: crate::owner::MAIN_ACC[1].load(Relaxed),
        installed_fns: crate::boot_stats::installs(),
        demand_compiles: crate::jit::DEMAND_TOTAL.load(Relaxed),
        o3_done: crate::jit::TIER1_INSTALLS.load(Relaxed) as u32,
        o3_queued: queued[1] as u32, o3_active: active[1] as u32,
        o2_done: crate::jit::O2_STATS[0].load(Relaxed) as u32,
        o2_queued: queued[0] as u32, o2_active: active[0] as u32,
        o3b_done, o3b_eligible, o3b_active,
        settle_active: crate::jit::settle_rebuild::running() || crate::jit::SETTLE_SWEEP_ACTIVE.load(Relaxed) > 0,
        label: [0; 40], label_len: 0,
    };
    for _ in 0..8 {
        let seq = LABEL_SEQ.load(Acquire);
        if seq & 1 != 0 { continue; }
        let words = LABEL_WORDS.each_ref().map(|w| w.load(Relaxed).to_le_bytes());
        std::sync::atomic::fence(Acquire);
        if LABEL_SEQ.load(Relaxed) == seq {
            for (dst, src) in snap.label.chunks_exact_mut(8).zip(&words) { dst.copy_from_slice(src); }
            snap.label_len = words[5][0].min(40);
            break;
        }
    }
    snap
}

/// A fn's path for one line: its last two segments without generics (`<T as Tr>::f` -> `T::f`),
/// a trailing ` [..]` note kept, at most 40 chars.
pub(crate) fn short_fn(name: &str) -> String {
    let (name, note) = match name.find(" [") {
        Some(i) => (&name[..i], &name[i..]),
        None => (name, ""),
    };
    // a qualified path's self type stands for it: `<T as Tr>::f` -> `T::f`
    let mut path = String::new();
    let mut rest = name;
    if let Some(inner) = name.strip_prefix('<') {
        let mut depth = 1;
        let end = inner.char_indices().find(|&(_, c)| {
            depth += (c == '<') as i32 - (c == '>') as i32;
            depth == 0
        });
        if let Some((e, _)) = end {
            path.push_str(inner[..e].split(" as ").next().unwrap_or("").trim_start_matches('<'));
            rest = &inner[e + 1..];
        }
    }
    path.push_str(rest);
    // generics out
    let mut flat = String::new();
    let mut depth = 0;
    for c in path.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            _ if depth == 0 => flat.push(c),
            _ => {}
        }
    }
    let parts: Vec<&str> = flat.rsplit("::").filter(|p| !p.is_empty()).take(2).collect();
    let mut s = parts.into_iter().rev().collect::<Vec<_>>().join("::");
    if s.is_empty() {
        // nothing nameable left (a path of generics only): the name as it is
        s = flat.trim().to_string();
        if s.is_empty() {
            s = name.to_string();
        }
    }
    let n = s.chars().count();
    if n > 40 {
        s = format!("…{}", s.chars().skip(n - 39).collect::<String>());
    }
    s + note
}

#[cfg(test)]
mod tests {
    #[test]
    fn short_fn_names() {
        use super::short_fn;
        assert_eq!(short_fn("a::b::Cx::hal_intake"), "Cx::hal_intake");
        assert_eq!(short_fn("<a::Foo<u8> as core::Bar>::baz [unverified]"), "Foo::baz [unverified]");
        assert_eq!(short_fn("x::Vec<T>::push"), "Vec::push");
        assert_eq!(short_fn("main"), "main");
        assert_eq!(short_fn("<<T as Tr>::X>::f"), "T::f");
        assert!(!short_fn("<{closure}> [unverified]").starts_with(' '));
    }

    #[test]
    fn a_ui_episode_lasts_while_its_waits_run_back_to_back() {
        use super::{in_episode, EPISODE_GAP_NS as GAP};
        let (frame, end) = (1_000_000_000, 2_000_000_000);
        assert!(!in_episode(0, 0, 0, end), "no wait yet: no episode");
        assert!(in_episode(1, 0, frame, end), "an open wait is an episode");
        assert!(in_episode(1, end, end + 1, end + 10 * GAP), "an open wait is one after a frame too");
        assert!(in_episode(0, end, frame, end + GAP - 1), "a wait that just ended, no frame since, goes on");
        assert!(!in_episode(0, end, frame, end + GAP), "a gap of EPISODE_GAP_NS ends it");
        assert!(!in_episode(0, end, end + 1, end + 2), "a frame since the last wait ends it at once");
    }

    #[test]
    fn overlapping_domain_waits_share_one_ui_episode() {
        isolated_test!(overlapping_domain_waits_share_one_ui_episode);
        use super::{ui_wait, ui_in_episode, UI_WAIT_START, UI_WAITING, Relaxed};
        use crate::owner::{call, Class};
        let outer = ui_wait();
        let start = UI_WAIT_START.load(Relaxed);
        std::thread::Builder::new().name("domain-ui".into()).spawn(move || {
            crate::domain::register_boot("fixture", 0x7200_0000);
            assert_ne!(crate::owner::current_thread(), crate::jit::MAIN_TID.load(Relaxed));
            call(Class::Program, || {
                assert_eq!(UI_WAITING.load(Relaxed), 2);
                assert_eq!(UI_WAIT_START.load(Relaxed), start);
                assert!(ui_in_episode());
            });
        }).unwrap().join().unwrap();
        assert_eq!(UI_WAITING.load(Relaxed), 1);
        assert!(ui_in_episode());
        drop(outer);
        assert_eq!(UI_WAITING.load(Relaxed), 0);
    }

    #[test]
    fn a_background_load_yields_once_per_open_wait_and_respects_cancellation() {
        isolated_test!(a_background_load_yields_once_per_open_wait_and_respects_cancellation);
        use super::{ui_wait_begin, ui_wait_end, yield_to_ui};
        let mut served = None;
        yield_to_ui(&mut served, || panic!("idle load yielded"));
        ui_wait_begin();
        let checked = std::cell::Cell::new(false);
        yield_to_ui(&mut served, || checked.replace(true));
        assert!(checked.get());
        assert_eq!(served, Some(super::UI_WAIT_START.load(super::Relaxed)));
        yield_to_ui(&mut served, || panic!("same wait stalled the next crate"));
        ui_wait_end();
        ui_wait_begin();
        let previous = served;
        yield_to_ui(&mut served, || true);
        assert_eq!(served, previous);
        ui_wait_end();
    }

    #[test]
    fn update_label_contended_never_spins_forever() {
        isolated_test!(update_label_contended_never_spins_forever);
        use super::{live_snapshot, ActiveLabelGuard, LABEL_WRITER};
        use std::{sync::{mpsc, Barrier}, time::Duration};

        let label = ActiveLabelGuard::enter(1, "boot::initial");
        let start = Barrier::new(3);
        std::thread::scope(|scope| {
            let held = LABEL_WRITER.lock().unwrap();
            for name in ["jit::foreground", "jit::background"] {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let _label = ActiveLabelGuard::enter(2, name);
                });
            }
            start.wait();
            let (tx, rx) = mpsc::channel();
            scope.spawn(move || tx.send(live_snapshot()).unwrap());
            let snap = rx.recv_timeout(Duration::from_secs(5)).expect("reader blocked behind a label writer");
            assert_eq!(&snap.label[..snap.label_len as usize], b"boot::initial");
            drop(held);
        });
        drop(label);
        assert_eq!(live_snapshot().label_len, 0);
    }

    #[test]
    fn live_snapshot_lock_free_seqlock_consistent() {
        isolated_test!(live_snapshot_lock_free_seqlock_consistent);
        use super::{ActiveLabelGuard, live_snapshot, short_fn_into};
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

        let snap_str = |s: &super::LiveJitSnapshot| -> String {
            assert!(s.label_len <= 40, "label_len {} > 40", s.label_len);
            std::str::from_utf8(&s.label[..s.label_len as usize])
                .expect("snapshot label must always be valid UTF-8")
                .to_owned()
        };

        // 1. Priority ordering (UI 3 > O3 2 > O3Baseline 1) and token-guarded drop.
        assert_eq!(snap_str(&live_snapshot()), "");
        let g1 = ActiveLabelGuard::enter(1, "app::mod_a::baseline_fn");
        assert_eq!(snap_str(&live_snapshot()), "mod_a::baseline_fn");
        let g2 = ActiveLabelGuard::enter(2, "app::mod_b::pgo_hot_fn");
        assert_eq!(snap_str(&live_snapshot()), "mod_b::pgo_hot_fn");
        let g1_suppressed = ActiveLabelGuard::enter(1, "app::mod_c::suppressed_fn");
        assert_eq!(snap_str(&live_snapshot()), "mod_b::pgo_hot_fn");
        drop(g1_suppressed);
        assert_eq!(snap_str(&live_snapshot()), "mod_b::pgo_hot_fn");
        drop(g1);
        assert_eq!(snap_str(&live_snapshot()), "mod_b::pgo_hot_fn");
        let g3 = ActiveLabelGuard::enter(3, "app::ui::demand_ui_fn");
        assert_eq!(snap_str(&live_snapshot()), "ui::demand_ui_fn");
        drop(g2);
        assert_eq!(snap_str(&live_snapshot()), "ui::demand_ui_fn");
        drop(g3);
        assert_eq!(snap_str(&live_snapshot()), "");

        // 2. Multi-byte UTF-8 and long-path truncation always stay <= 40 bytes on char boundaries.
        for sample in [
            "a::b::very_long_type_name_exceeding_forty_bytes::very_long_method_name_12345",
            "<a::Foo<u8> as core::Bar>::baz [unverified]",
            "crate_x::αβγδεζηθικλμνξοπρστυφχψω::😀🎉🚀✨😀🎉🚀✨😀🎉🚀✨",
            "x::😀😀😀😀😀😀😀😀😀😀😀😀",
            "a::😀😀😀😀😀😀😀😀😀😀",
        ] {
            let mut buf = [0u8; 40];
            let len = short_fn_into(sample, &mut buf);
            assert!(len <= 40);
            let s = std::str::from_utf8(&buf[..len as usize]).expect("valid UTF-8");
            let g = ActiveLabelGuard::enter(2, sample);
            assert_eq!(snap_str(&live_snapshot()), s);
            drop(g);
        }
        assert_eq!(snap_str(&live_snapshot()), "");

        // 3. Lock-free counter visibility.
        let previous_installs = crate::boot_stats::installs();
        crate::boot_stats::fn_installed(0, false, 16);
        super::UI_WAIT_SUM.store(123_456, Ordering::Relaxed);
        crate::jit::DEMAND_TOTAL.store(7, Ordering::Relaxed);
        crate::jit::TIER1_INSTALLS.store(11, Ordering::Relaxed);
        crate::jit::O2_STATS[0].store(5, Ordering::Relaxed);
        {
            let _settle = crate::jit::SettleSweepGuard::enter();
            let s = live_snapshot();
            assert_eq!(s.installed_fns, previous_installs + 1);
            assert_eq!(s.ui_wait_ns, 123_456);
            assert_eq!(s.demand_compiles, 7);
            assert_eq!(s.o3_done, 11);
            assert_eq!(s.o2_done, 5);
            assert!(s.settle_active);
        }
        assert!(!live_snapshot().settle_active);

        // 4. Multi-thread seqlock stress: zero torn or invalid-UTF-8 labels.
        let inputs: &[(u8, &str)] = &[
            (1, "app::wave_one::alpha_baseline_worker_fn_11111111111111111111"),
            (2, "app::pgo_tier::beta_profiled_o3_worker_αβγδεζηθικλμνξοπρστυ"),
            (3, "app::ui_main::gamma_demand_compile_😀🎉🚀✨😀🎉🚀✨😀🎉🚀✨"),
        ];
        let allowed: Vec<String> = inputs
            .iter()
            .map(|&(_, name)| {
                let mut buf = [0u8; 40];
                let len = short_fn_into(name, &mut buf);
                std::str::from_utf8(&buf[..len as usize]).unwrap().to_owned()
            })
            .collect();
        let stop = Arc::new(AtomicBool::new(false));
        let writers: Vec<_> = inputs
            .iter()
            .copied()
            .map(|(prio, name)| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut i = 0u32;
                    while !stop.load(Ordering::Relaxed) || i < 200 {
                        let _g = ActiveLabelGuard::enter(prio, name);
                        if i & 7 == 0 { std::thread::yield_now(); }
                        i = i.wrapping_add(1);
                    }
                })
            })
            .collect();
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let allowed = allowed.clone();
                std::thread::spawn(move || {
                    let mut saw_non_empty = 0usize;
                    for _ in 0..20_000 {
                        let s = live_snapshot();
                        assert!(s.label_len <= 40);
                        let text = std::str::from_utf8(&s.label[..s.label_len as usize])
                            .expect("seqlock must never expose invalid UTF-8");
                        if !text.is_empty() {
                            saw_non_empty += 1;
                            assert!(
                                allowed.iter().any(|a| a == text),
                                "seqlock exposed torn label: {text:?} (allowed: {allowed:?})"
                            );
                        }
                    }
                    saw_non_empty
                })
            })
            .collect();
        let total_non_empty: usize = readers.into_iter().map(|h| h.join().unwrap()).sum();
        stop.store(true, Ordering::Relaxed);
        for w in writers { w.join().unwrap(); }
        assert!(total_non_empty > 0, "readers should observe active labels under contention");
        assert_eq!(live_snapshot().label_len, 0, "label must be cleared once all writers drop");
    }
}

/// ns the UI thread has spent in JIT waits so far, its open one included (atomics only: why-hung
/// reads it while threads may hold the queue locks `activity` takes).
pub fn ui_wait_ns() -> u64 {
    let mut ns = UI_WAIT_SUM.load(Relaxed);
    if UI_WAITING.load(Relaxed) > 0 {
        ns += wall_ns().saturating_sub(UI_WAIT_START.load(Relaxed));
    }
    ns
}

/// What the JIT is doing now and has done so far.
pub fn activity() -> Activity {
    let ui_waiting = UI_WAITING.load(Relaxed) > 0;
    let ui_wait_ns = ui_wait_ns();
    let (o3, o3_running, o3_slot) = crate::jit::o3_counts();
    let (o2, o2_running, o2_done) = crate::jit::o2_counts();
    let ahead_running = crate::jit::ahead_running();
    Activity {
        o3,
        o3_running,
        o3_slot,
        o2,
        o2_running,
        ahead: ahead_progress().1,
        ahead_running,
        ui_waiting,
        ui_wait_ns,
        settling: crate::jit::settle_rebuild::running(),
        compiled: crate::jit::COMPILED_FNS.load(Relaxed),
        ahead_done: AHEAD_DONE.load(Relaxed),
        o2_done,
        o3_done: crate::jit::o3_finished(),
        linked: crate::cache::warm_count::get(crate::cache::warm_count::HIT),
    }
}

/// The app is ready after its first present (false before it): its UI has not been blocked on the
/// JIT (an episode of BLOCK_SHOW_NS or more, `ui_blocked_ns`) for `quiet_ns`. Short first compiles
/// and the builds and links still queued ahead do not hold it: the warm-up veil, like the JIT ring,
/// shows only past a real wait.
pub fn ready(quiet_ns: u64) -> bool {
    let fp = present_ns();
    fp != 0 && ui_blocked_ns() < BLOCK_SHOW_NS && wall_ns().saturating_sub(EP_BLOCKED_AT.load(Relaxed).max(fp)) >= quiet_ns
}

fn present_ns() -> u64 {
    FIRST_PRESENT_NS.load(Relaxed)
}

fn in_window(t: u64) -> bool {
    let fp = present_ns();
    fp != 0 && t >= fp && t < fp + WINDOW_NS
}

/// The lines are `--verbose` (RELAX_VERBOSE=1) diagnostics; the counters always run.
fn verbose() -> bool {
    crate::run::VERBOSE.load(Relaxed)
}

fn may_log() -> bool {
    verbose() && LOGGED.fetch_add(1, Relaxed) < if owner_long_all() { 20 * LOG_MAX } else { LOG_MAX }
}

/// RELAX_OWNER_LONG=1: every long owner request of the run is logged, not only the first
/// windows' (diagnostics of what the UI's requests queued behind)
fn owner_long_all() -> bool {
    static ALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ALL.get_or_init(|| std::env::var_os("RELAX_OWNER_LONG").is_some())
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

/// RELAX_POSTFRAME_LOG=<path>: every main-thread lazy compile after the first present, one
/// line each as it ends (appended): ms after the present, wall ms, how, typeck ahead, owner queue,
/// front, back, finish, in-flight wait (ms), the slot's key (its instance; the fn name when no
/// front ran). A diagnostic: the key is made on the owner thread in the front's request.
pub(crate) fn log_on() -> bool {
    LOG.get_or_init(|| std::env::var_os("RELAX_POSTFRAME_LOG").and_then(|p| crate::zone_alloc::kept_with(|| std::fs::OpenOptions::new().create(true).append(true).open(p).ok().map(std::sync::Mutex::new)))).is_some()
}
static LOG: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
/// the key of the main thread's compile the owner ran a front for (log_on only)
pub(crate) static LOG_KEY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// A main-thread lazy compile ended (jit::compile_slot_on_stack_rt): `name` is its fn.
pub(crate) fn main_compile(name: &str, r: &MainCompile) {
    let fp = present_ns();
    let key = if log_on() { std::mem::take(&mut *LOG_KEY.lock().unwrap()) } else { String::new() };
    if fp == 0 || r.start < fp {
        if fp == 0 {
            BEFORE[0].fetch_add(1, Relaxed);
            BEFORE[1].fetch_add(r.end.saturating_sub(r.start), Relaxed);
            for (a, &ns) in r.ns.iter().enumerate() {
                BEFORE[a + 2].fetch_add(ns, Relaxed);
            }
            for (a, &ns) in r.cpu.iter().enumerate() {
                BEFORE[a + 8].fetch_add(ns, Relaxed);
            }
            if let Some(h) = BEFORE_HOW.get(r.how as usize) {
                h.fetch_add(1, Relaxed);
            }
        }
        return;
    }
    if crate::jit::QUIT_SEEN.load(Relaxed) {
        return;
    }
    let dt = r.end.saturating_sub(r.start);
    if let Some(Some(f)) = LOG.get() {
        use std::io::Write;
        let how = crate::jit::MAIN_HOW_NAMES.get(r.how as usize).copied().unwrap_or("?");
        let line = crate::zone_alloc::kept_with(|| format!("{:.3} {:.3} {} {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} {}\n", ms(r.start - fp), ms(dt), how, ms(r.ns[0]), ms(r.ns[1]), ms(r.ns[2]), ms(r.ns[3]), ms(r.ns[4]), ms(r.ns[5]), if key.is_empty() { name } else { &key }));
        let _ = f.lock().unwrap().write_all(line.as_bytes());
    }
    MAIN_COMPILE_NS.fetch_add(dt, Relaxed);
    MAIN_COMPILES.fetch_add(1, Relaxed);
    if in_window(r.start) {
        COMPILES[0].fetch_add(1, Relaxed);
        COMPILES[1].fetch_add(dt, Relaxed);
        for (a, &ns) in r.ns.iter().enumerate() {
            COMPILES[a + 2].fetch_add(ns, Relaxed);
        }
        if dt >= STALL_LOG_NS {
            COMPILES[8].fetch_add(1, Relaxed);
        }
        if let Some(h) = HOW.get(r.how as usize) {
            h[0].fetch_add(1, Relaxed);
            h[1].fetch_add(dt, Relaxed);
        }
    }
    if dt >= STALL_LOG_NS && may_log() {
        let behind = match r.behind {
            0 => "-".to_string(),
            c => format!("{} for `{}` from {}", crate::owner::CLASS_NAMES[(c - 1) as usize], crate::os::thread::name(r.behind_from), r.behind_site.map_or("?".to_string(), |l| format!("{}:{}", l.file().rsplit('/').next().unwrap_or(""), l.line()))),
        };
        eprintln!(
            "relax main stall: `{}` {:.1} ms at +{:.2} s after the first present (owner queue {:.1} ms, longest behind {} {:.1} ms; typeck ahead {:.1}, front {:.1}, back {:.1}, finish {:.1}, in-flight wait {:.1} ms; at its start {} compile jobs ran, queued: speculative {}, O2 {}, O3 {})",
            name,
            ms(dt),
            (r.start - fp) as f64 / 1e9,
            ms(r.ns[1]),
            behind,
            ms(r.behind_ns),
            ms(r.ns[0]),
            ms(r.ns[2]),
            ms(r.ns[3]),
            ms(r.ns[4]),
            ms(r.ns[5]),
            r.jobs,
            r.queued[0],
            r.queued[1],
            r.queued[2]
        );
    }
    summary_due(r.end);
}

/// A main-thread owner request ended after the present (owner::request): waited `w` ns from `t0`.
/// The cold start's critical path at the first present (one line): the main thread's compiles
/// before it, where their wall went, its owner requests and what the owner thread was busy with.
pub(crate) fn before_present_line(main_ns: u64) -> String {
    let b = |i: usize| BEFORE[i].load(Relaxed) as f64 / 1e6;
    let m = |i: usize| crate::owner::MAIN_ACC[i].load(Relaxed);
    let how: Vec<String> = crate::jit::MAIN_HOW_NAMES.iter().enumerate().filter(|(i, _)| BEFORE_HOW[*i].load(Relaxed) > 0).map(|(i, n)| format!("{} {}", n, BEFORE_HOW[i].load(Relaxed))).collect();
    let busy = |i: usize| crate::owner::BUSY_NS[i].load(Relaxed) as f64 / 1e6;
    format!(
        "relax before the first present: main {:.0} ms after its start, {} main-thread compiles ({}) {:.0} ms wall: typeck ahead {:.0}, owner queue {:.0}, front {:.0}, back {:.0}, finish {:.0}, in-flight {:.0} ms; cpu front {:.0}, opt {:.0}, codegen {:.0} ms; main's owner requests {} waited {:.0} ms (queue {:.0}, wake {:.0}); owner busy: job {:.0}, publish {:.0}, program {:.0}, background {:.0} ms",
        main_ns as f64 / 1e6, BEFORE[0].load(Relaxed), how.join(", "), b(1), b(2), b(3), b(4), b(5), b(6), b(7), b(8), b(9), b(10),
        m(0), m(1) as f64 / 1e6, m(2) as f64 / 1e6, m(3) as f64 / 1e6, busy(0), busy(1), busy(2), busy(3)
    ) + &{
        let a = |i: usize| crate::jit::AHEAD_STATS[i].load(Relaxed);
        let w = |i: usize| crate::jit::MAIN_AHEAD_WAIT[i].load(Relaxed);
        format!("; checks ahead: {} bodies ({} taken), cpu callers {:.0} ms, helpers {:.0} ms, main waited for a helper's check {}x {:.0} ms, main waited for a helper's lowering {}x {:.0} ms, main's cpu in them {:.0} ms of which lowering its slots {:.0} ms; lowered ahead {} ({} taken) {:.0} ms; looked ahead {} bodies",
            a(0), a(1), a(3) as f64 / 1e6, a(4) as f64 / 1e6, w(0), w(1) as f64 / 1e6, w(4), w(5) as f64 / 1e6, w(3) as f64 / 1e6, w(2) as f64 / 1e6, a(5), a(6), a(7) as f64 / 1e6, crate::jit::LOOK_QUEUED.load(Relaxed))
    } + &{
        let o = |r: usize, i: usize| crate::jit::OWNER_LOWERS[r][i].load(Relaxed);
        format!("; owner's own lowerings: of bodies checked ahead {} ({:.0} ms), by const eval {} ({:.0} ms), checked on the owner {} ({:.0} ms), closures {} ({:.0} ms), requests' own slots checked ahead {} ({:.0} ms); main's lowerings ahead of its slots by result: {}",
            o(0, 0), o(0, 1) as f64 / 1e6, o(1, 0), o(1, 1) as f64 / 1e6, o(2, 0), o(2, 1) as f64 / 1e6, o(3, 0), o(3, 1) as f64 / 1e6, o(4, 0), o(4, 1) as f64 / 1e6,
            crate::jit::MAIN_LOWER_WHY.iter().enumerate().filter(|(_, n)| n.load(Relaxed) > 0).map(|(i, n)| format!("af{} {}", i, n.load(Relaxed))).collect::<Vec<_>>().join(", "))
    } + &format!("; bodies type-checked {} ({} of them by the app check, before main or beside it: {} crates, {:.0} ms)",
        crate::type_queries::BODIES_CHECKED.load(Relaxed), crate::check::RUN_CHECK[1].load(Relaxed), crate::check::RUN_CHECK[0].load(Relaxed), crate::check::RUN_CHECK[2].load(Relaxed) as f64 / 1e6)
        + &format!("; process cpu {:.0} ms since its start", crate::first_frame::process_cpu_ns() as f64 / 1e6)
}

pub(crate) fn main_owner_wait(t0: u64, w: u64) {
    if in_window(t0) {
        OWNER[0].fetch_add(1, Relaxed);
        OWNER[1].fetch_add(w, Relaxed);
    }
}

/// The owner served a request of class `class` asked at `site` by thread `from` from `t0` to `t1`;
/// `foreground` program-thread requests were queued at its end. Nested requests count in their
/// outer one too.
pub(crate) fn owner_served(class: usize, site: &std::panic::Location<'_>, from: u64, t0: u64, t1: u64, foreground: u32) {
    let fp = present_ns();
    if fp == 0 || t0 < fp || crate::jit::QUIT_SEEN.load(Relaxed) {
        return;
    }
    let dt = t1.saturating_sub(t0);
    if in_window(t0) {
        SERVED[class].fetch_add(dt, Relaxed);
        if foreground > 0 {
            SERVED_BLOCKING[class].fetch_add(dt, Relaxed);
        }
    }
    // RELAX_OWNER_LONG=1: every long request of the run, not only the first windows'
    let all = owner_long_all();
    if dt >= STALL_LOG_NS && (all || t0 < fp + 3 * WINDOW_NS) && may_log() {
        eprintln!(
            "relax owner long: {} request of `{}` from {}:{} served {:.1} ms at +{:.2} s ({} program-thread requests queued at its end)",
            crate::owner::CLASS_NAMES[class],
            crate::os::thread::name(from),
            site.file().rsplit('/').next().unwrap_or(""),
            site.line(),
            ms(dt),
            (t0 - fp) as f64 / 1e9,
            foreground
        );
    }
}

/// A real-time thread's lazy compile began at `t0` and stalled it `dt` ns.
pub(crate) fn rt_compile(t0: u64, dt: u64) {
    if in_window(t0) {
        RT[0].fetch_add(1, Relaxed);
        RT[1].fetch_add(dt, Relaxed);
    }
}

/// Frames the program presented (the `jit` answer's fps).
pub static FRAMES: AtomicU64 = AtomicU64::new(0);
/// The startup image's window has closed (image_window_open): at the first frame after the first
/// present in which the main thread made no lazy compile, or past IMAGE_WINDOW_NS
static IMAGE_WINDOW_CLOSED: AtomicBool = AtomicBool::new(false);
/// The main thread's lazy compiles after the first present (main_compile), and their count when
/// the last frame ended: a frame that ends with the same count reached no new code on main
static MAIN_COMPILES: AtomicU64 = AtomicU64::new(0);
static MAIN_COMPILES_AT_FRAME: AtomicU64 = AtomicU64::new(0);
/// How long after the first present the startup image's window stays open at most (an app that
/// reaches new code on main in every frame: past it the slots stay lazy, or the manifest's tail)
pub(crate) const IMAGE_WINDOW_NS: u64 = 1_000_000_000;
/// Only the manifest seed thread waits here. An unpark's permit covers a close racing its park;
/// the frame/present hooks take no lock and never wait for the installer.
static IMAGE_WINDOW_WAITER: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();

pub(crate) fn wake_image_window() {
    if let Some(t) = IMAGE_WINDOW_WAITER.get() { t.unpark(); }
}

/// Wait off the owner until the image window closes, or background work stops. The only timed
/// wait is to the window's actual deadline, not a polling interval (a quiet app may draw no more).
pub(crate) fn wait_image_window_closed(stop: &dyn Fn() -> bool) -> bool {
    let _ = IMAGE_WINDOW_WAITER.set(std::thread::current());
    crate::run_threads::on_end(wake_image_window);
    loop {
        if stop() || crate::run_threads::ending() { return false; }
        if !image_window_open() { return true; }
        let fp = present_ns();
        if fp == 0 {
            std::thread::park();
        } else {
            let left = (fp + IMAGE_WINDOW_NS).saturating_sub(wall_ns());
            if left != 0 { std::thread::park_timeout(std::time::Duration::from_nanos(left)); }
        }
    }
}

/// The UI thread's first frames after the first present are on: the present is less than a second
/// old, or the UI thread is still in the burst of JIT waits that began with them (jit::ui_burst).
/// False before any present (a program that presents nothing has no first frames).
pub fn in_first_frames() -> bool {
    let fp = present_ns();
    fp != 0 && (wall_ns() < fp + 1_000_000_000 || crate::jit::ui_burst() && wall_ns() < fp + 10_000_000_000)
}

/// The startup image's window: until the first present, and then until the first frame after it
/// in which the main thread made no lazy compile (at most IMAGE_WINDOW_NS). The slots a call
/// reached in it are the next start's image (jit.rs ORDER_PRESENT_LEN, startup_set_called): the
/// first frames after the present call hundreds of fns no earlier frame did, and those are
/// prelinked at the next start instead. A window that closed at the frame after the present (by
/// count, not by quiet) left the burst out: a large app's 157-500 cache loads on main came after
/// that frame, +1 to +19 ms after the present, and every start linked them again on the UI thread.
pub fn image_window_open() -> bool {
    let fp = present_ns();
    fp == 0 || !IMAGE_WINDOW_CLOSED.load(Relaxed) && wall_ns() < fp + IMAGE_WINDOW_NS
}

/// The live patches the newest window frame on the glass was built with (makepad-platform calls
/// the loader symbol `relax_frame_patch` before `relax_frame_done`): `inspect live`'s
/// `frame_patch`, which devhub's "→ frame" of a live edit waits for. A frame count says nothing
/// about the edit in an app that animates.
pub static FRAME_PATCH: AtomicU64 = AtomicU64::new(0);

pub(crate) extern "C" fn relax_frame_patch(patches: u64) {
    FRAME_PATCH.fetch_max(patches, Relaxed);
}

/// The program presented a frame (makepad-platform calls the loader symbol `relax_frame_done`
/// after each frame the HAL finished; on the thread that handles the HAL's events).
pub extern "C" fn relax_frame_done() {
    FRAMES.fetch_add(1, Relaxed);
    let now = wall_ns();
    let fp = present_ns();
    // an open UI wait's part so far belongs to the episode this frame ends
    if UI_WAITING.load(Relaxed) > 0 && fp != 0 {
        let start = UI_WAIT_START.load(Relaxed).max(fp).max(LAST_FRAME.load(Relaxed));
        let dt = now.saturating_sub(start);
        if !crate::jit::QUIT_SEEN.load(Relaxed) {
            EP_ALL.fetch_add(dt, Relaxed);
        }
        episode_at(EP_SUM.load(Relaxed) + dt, now);
    }
    let last = LAST_FRAME.swap(now, Relaxed);
    let lazy = MAIN_COMPILES.load(Relaxed);
    let lazy_before = MAIN_COMPILES_AT_FRAME.swap(lazy, Relaxed);
    // a frame that ended after the present's frame: the window closes once main reached no new
    // code in a whole frame (its bound closes it too: image_window_open)
    let bound = now >= fp + IMAGE_WINDOW_NS;
    if fp != 0 && last >= fp && (lazy == lazy_before || bound) && !IMAGE_WINDOW_CLOSED.swap(true, Relaxed) {
        wake_image_window();
        if crate::run::VERBOSE.load(Relaxed) {
            eprintln!("relax startup image window closed at +{:.0} ms after the first present ({} startup slots; {}, {} main-thread lazy compiles after the present)",
                ms(now - fp), crate::jit::ORDER_PRESENT_LEN.load(Relaxed), if bound { "its bound" } else { "a frame without one" }, lazy);
        }
    }
    episode_end();
    let compiled = MAIN_COMPILE_NS.load(Relaxed);
    let compiled_before = COMPILED_AT_LAST.swap(compiled, Relaxed);
    if fp == 0 || last < fp || crate::jit::QUIT_SEEN.load(Relaxed) {
        return;
    }
    let gap = now - last;
    if in_window(now) {
        GAPS[0].fetch_add(1, Relaxed);
        if gap >= FRAME_GAP_NS {
            GAPS[1].fetch_add(1, Relaxed);
            GAPS[2].fetch_add(gap, Relaxed);
            GAPS[3].fetch_max(gap, Relaxed);
        }
    }
    if gap >= FRAME_GAP_NS && now < fp + 3 * WINDOW_NS && may_log() {
        eprintln!(
            "relax frame gap: {:.0} ms ending at +{:.2} s after the first present ({:.0} ms of it main-thread lazy compiles)",
            ms(gap),
            (now - fp) as f64 / 1e9,
            ms(compiled.saturating_sub(compiled_before))
        );
    }
    summary_due(now);
}

fn summary_due(now: u64) {
    let fp = present_ns();
    if fp != 0 && now >= fp + WINDOW_NS && !SUMMARY_DONE.swap(true, Relaxed) && verbose() {
        eprintln!("{}", summary());
    }
}

fn served(a: &[AtomicU64; crate::owner::CLASSES]) -> String {
    (0..crate::owner::CLASSES).map(|c| format!("{} {:.0}", crate::owner::CLASS_NAMES[c], ms(a[c].load(Relaxed)))).collect::<Vec<_>>().join(", ")
}

static LAST: AtomicU64 = AtomicU64::new(u64::MAX);

static LAST_AT: AtomicU64 = AtomicU64::new(0);

/// A burst of the ahead helpers ended (jit::ahead_helper): their work since the present, when it
/// changed since the last report.
pub(crate) fn ahead_over() {
    let fp = present_ns();
    let n = crate::jit::AHEAD_STATS[0].load(Relaxed);
    let now = wall_ns();
    // (at most one line per 5 s)
    if fp == 0 || !verbose() || crate::jit::QUIT_SEEN.load(Relaxed) || LAST.load(Relaxed) == n || now < LAST_AT.load(Relaxed) + 5_000_000_000 {
        return;
    }
    LAST.store(n, Relaxed);
    LAST_AT.store(now, Relaxed);
    eprintln!("{} (a burst ended at +{:.1} s)", ahead_line(), (wall_ns() - fp) as f64 / 1e9);
}

fn ahead_line() -> String {
    let ah = |i: usize| crate::jit::AHEAD_STATS[i].load(Relaxed).saturating_sub(crate::jit::AHEAD_AT_PRESENT[i].load(Relaxed));
    format!("relax post-present ahead since the present: {} bodies checked ({} taken by builds, {} dropped untaken at burst ends, {} late: their build had begun), cpu off the UI thread {:.0} ms, on it {:.0} ms; {} lowered ({} taken), cpu {:.0} ms; {}",
        ah(0), ah(1), crate::jit::AHEAD_DROPPED.load(Relaxed), crate::jit::AHEAD_LATE.load(Relaxed), ms(ah(4)), ms(ah(3)), ah(5), ah(6), ms(ah(7)), crate::jit::bmemo::line())
}

/// The window's sums (one line).
pub fn summary() -> String {
    let c = |i: usize| COMPILES[i].load(Relaxed);
    let g = |i: usize| GAPS[i].load(Relaxed);
    format!(
        "{}\nrelax post-present {:.0} s: main thread stalled {:.1} ms in {} lazy compiles ({} of {:.0} ms or more; owner queue {:.1}, typeck ahead {:.1}, front {:.1}, back {:.1}, finish {:.1}, in-flight wait {:.1} ms; by how: {}), {} owner requests waited {:.1} ms in all; real-time threads stalled {:.1} ms in {} lazy compiles; {} frames, {} gaps of {:.0} ms or more ({:.0} ms, longest {:.0} ms); owner served ms {} (with program-thread requests queued at the end: {})",
        ahead_line(),
        WINDOW_NS as f64 / 1e9,
        ms(c(1)),
        c(0),
        c(8),
        ms(STALL_LOG_NS),
        ms(c(3)),
        ms(c(2)),
        ms(c(4)),
        ms(c(5)),
        ms(c(6)),
        ms(c(7)),
        (0..7).map(|k| format!("{} {} ({:.0} ms)", crate::jit::MAIN_HOW_NAMES[k], HOW[k][0].load(Relaxed), ms(HOW[k][1].load(Relaxed)))).collect::<Vec<_>>().join(", "),
        OWNER[0].load(Relaxed),
        ms(OWNER[1].load(Relaxed)),
        ms(RT[1].load(Relaxed)),
        RT[0].load(Relaxed),
        g(0),
        g(1),
        ms(FRAME_GAP_NS),
        ms(g(2)),
        ms(g(3)),
        served(&SERVED),
        served(&SERVED_BLOCKING)
    )
}

/// The compile time the last frame saw.
static COMPILED_AT_LAST: AtomicU64 = AtomicU64::new(0);

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&COMPILES, [const { AtomicU64::new(0) }; 9]);
    reset(&OWNER, [const { AtomicU64::new(0) }; 2]);
    reset(&RT, [const { AtomicU64::new(0) }; 2]);
    reset(&GAPS, [const { AtomicU64::new(0) }; 4]);
    reset(&MAIN_COMPILE_NS, AtomicU64::new(0));
    reset(&LAST_FRAME, AtomicU64::new(0));
    reset(&LOGGED, AtomicU64::new(0));
    reset(&HOW, [const { [const { AtomicU64::new(0) }; 2] }; 7]);
    reset(&SUMMARY_DONE, AtomicBool::new(false));
    reset(&SERVED, [const { AtomicU64::new(0) }; crate::owner::CLASSES]);
    reset(&SERVED_BLOCKING, [const { AtomicU64::new(0) }; crate::owner::CLASSES]);
    reset(&BEFORE, [const { AtomicU64::new(0) }; 11]);
    reset(&BEFORE_HOW, [const { AtomicU64::new(0) }; 7]);
    reset(&UI_WAITING, AtomicU64::new(0));
    reset(&HYDRATE_WRITER, relax_session::sync::Mutex::new(()));
    reset(&HYDRATE_SEQ, AtomicU64::new(0));
    reset(&HYDRATE_WORDS, [const { [const { AtomicU64::new(0) }; 7] }; 2]);
    reset(&UI_WAIT_START, AtomicU64::new(0));
    reset(&UI_WAIT_END, AtomicU64::new(0));
    reset(&LABEL_WRITER, relax_session::sync::Mutex::new(()));
    reset(&LABEL_SEQ, AtomicU64::new(0));
    reset(&LABEL_WORDS, [const { AtomicU64::new(0) }; 6]);
    reset(&LABEL_TOKEN, AtomicU32::new(1));
    reset(&UI_WAIT_SUM, AtomicU64::new(0));
    reset(&AHEAD_DONE, AtomicU64::new(0));
    reset(&EP_SUM, AtomicU64::new(0));
    reset(&EP_SHOWN, AtomicBool::new(false));
    reset(&EP_MAX, AtomicU64::new(0));
    reset(&EP_ALL, AtomicU64::new(0));
    reset(&EP_BLOCKS, AtomicU64::new(0));
    reset(&EP_BLOCKED_AT, AtomicU64::new(0));
    reset(&LOG_KEY, std::sync::Mutex::new(String::new()));
    reset(&FRAMES, AtomicU64::new(0));
    reset(&IMAGE_WINDOW_CLOSED, AtomicBool::new(false));
    reset(&MAIN_COMPILES, AtomicU64::new(0));
    reset(&MAIN_COMPILES_AT_FRAME, AtomicU64::new(0));
    reset(&IMAGE_WINDOW_WAITER, std::sync::OnceLock::new());
    reset(&FRAME_PATCH, AtomicU64::new(0));
    reset(&COMPILED_AT_LAST, AtomicU64::new(0));
    reset(&LAST, AtomicU64::new(u64::MAX));
    reset(&LAST_AT, AtomicU64::new(0));
}
