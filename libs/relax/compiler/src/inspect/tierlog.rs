//! The tier-up decision log: what the JIT decided about each slot's way to O3, so `why-tier <fn>`
//! can say why a fn is not at O3 (a dropped build with no retier budget left, a refused build, ...).
//!
//! Decision points (jit.rs: the O3 queue, O3 builds) record an event into a lock-free ring; the O3
//! workers and `why-tier` fold the ring into per-slot histories (counts per kind, the last events).
//! Only slots with a decision beyond being armed get a history; a tier record being armed (every
//! O1 install) only updates an existing one.

use super::flightrec::Slots;
use relax_session::sync::Mutex;
use std::collections::HashMap;

/// Event kinds (`Ev::ev`).
pub mod ev {
    /// the slot's tier record started for new code: `why` = ARM_* , `b` = the code
    pub const ARM: u8 = 1;
    /// queued for O3: `why` = the queue reason (Q_*)
    pub const QUEUE: u8 = 2;
    /// a worker took it from the queue: `why` = queue reason, `a` = ns it waited
    pub const POP: u8 = 3;
    /// O3 code installed: `a` = build ns (cpu)
    pub const O3_INSTALLED: u8 = 4;
    /// an O3 build was dropped: `why` = DROP_*
    pub const O3_DROPPED: u8 = 5;
    /// an O3 build was not even started: `why` = REFUSE_*
    pub const O3_REFUSED: u8 = 6;
    /// queued to be built again (retier): `a` = retiers used
    pub const RETIER: u8 = 7;
    /// a retier was refused: the budget (RETIERS) is used up
    pub const RETIER_SPENT: u8 = 8;
    /// an O3 build panicked (dropped for it)
    pub const O3_PANIC: u8 = 9;
    pub const N: usize = 10;
    pub const NAMES: [&str; N] = ["?", "armed", "queued", "taken", "O3 installed", "O3 dropped", "O3 refused", "retier", "retier refused", "O3 panicked"];
}

pub const ARM_NEW: u8 = 0;
pub const ARM_REARM: u8 = 1;
pub const ARM_IMAGE: u8 = 2;
pub const ARM_WHY: [&str; 3] = ["new code", "new code in place of the old", "startup image"];

pub const DROP_PANIC: u8 = 0;
pub const DROP_CODEGEN: u8 = 1;
pub const DROP_PATCH: u8 = 2;
pub const DROP_SLOT_CHANGED: u8 = 3;
pub const DROP_LINK: u8 = 4;
pub const DROP_LEAN: u8 = 5;
pub const DROP_WHY: [&str; 6] = ["build panicked", "codegen error", "a patch changed meanwhile", "the slot changed meanwhile (other code installed)", "link check failed", "the code window is lean (only slots without code get code)"];

pub const REFUSE_VERDICT: u8 = 0;
pub const REFUSE_TAKE: u8 = 1;
/// its take gave way again with nothing changed since its last one (jit::count_again_after_bail)
pub const REFUSE_UNCHANGED: u8 = 2;
pub const REFUSE_WHY: [&str; 3] = ["not allowed (borrow-check verdict pending, or a patch without a clean verdict)", "its snapshot bailed", "its take gave way again with nothing changed since the last one: it waits for a build on the owner or an edit"];

/// Queue reasons (jit Q_*)
pub const Q_WHY: [&str; 2] = ["retier", "marked"];

/// One decision.
#[derive(Clone, Copy, Default)]
pub struct Ev {
    /// wall ns since the process start
    pub t: u64,
    pub slot: u32,
    pub ev: u8,
    pub why: u8,
    pub a: u64,
    pub b: u64,
}

const RING_LEN: usize = 1 << 15;
static RING: std::sync::OnceLock<Slots<Ev>> = std::sync::OnceLock::new();

/// The ring exists (called where allocating is fine: arming counters, starting the O3 workers).
pub fn init() {
    if RING.get().is_none() {
        crate::zone_alloc::kept_with(|| {
            let _ = RING.get_or_init(|| Slots::new(RING_LEN));
        });
    }
}

/// Records a decision (any thread; atomics only).
#[inline]
pub fn note(slot: u32, ev: u8, why: u8, a: u64, b: u64) {
    if let Some(r) = RING.get() {
        r.push(Ev { t: crate::clock::wall_ns(), slot, ev, why, a, b });
    }
}

/// What a take's bail ran into (`owner::forbid_in_publish`).
const TAKE_BAILS: [&str; 7] = ["front", "promoted initializer", "initializer", "jit", "a front write", "a wait", "a request"];

/// An O3 build not started: its take bailed on `what`, needing `slot`'s front, after `rounds` rounds;
/// `front_why` is what this thread's last front made nothing for (an index of PREFRONT_FAIL_NAMES).
pub fn note_take_bail(slot: u32, what: &str, needs: Option<u32>, rounds: u32, front_why: u8) {
    let what = TAKE_BAILS.iter().position(|w| *w == what).unwrap_or(TAKE_BAILS.len()) as u64;
    note(slot, ev::O3_REFUSED, REFUSE_TAKE, what | (rounds as u64) << 8 | (front_why as u64) << 40, needs.map_or(0, |s| s as u64 + 1));
}

fn describe_take_bail(e: &Ev) -> String {
    let what = TAKE_BAILS.get((e.a & 0xff) as usize).copied().unwrap_or("?");
    let rounds = (e.a >> 8) & 0xffff_ffff;
    let front = crate::jit::PREFRONT_FAIL_NAMES.get((e.a >> 40) as usize).copied().unwrap_or("?");
    let needs = if e.b == 0 { String::new() } else { format!(" of S{}", e.b - 1) };
    format!("its snapshot bailed on {what}{needs} after {rounds} rounds (the last front made nothing for: {front})")
}

/// A tier record was armed (unit lock held, never a program thread's hot path): only a slot that
/// already has a history records it (every O1 install arms its slot: through the ring that flooded
/// it at startup).
pub fn note_arm(slot: u32, why: u8, code: u64) {
    let Ok(mut g) = STORE.try_lock() else { return };
    let Some(st) = g.as_mut() else { return };
    if let Some(h) = st.by.get_mut(&slot) {
        let _k = crate::zone_alloc::kept();
        fold(h, Ev { t: crate::clock::wall_ns(), slot, ev: ev::ARM, why, a: 0, b: code });
    }
}

/// Recent events kept per slot.
const RECENT: usize = 8;
/// At most this many slots get a history (the rest are counted).
pub const MAX_SLOTS: usize = 1 << 15;

#[derive(Clone, Default)]
pub struct Hist {
    /// events by kind
    pub n: [u32; ev::N],
    /// first and last time (ms of the run) per kind
    pub first_ms: [u32; ev::N],
    pub last_ms: [u32; ev::N],
    /// the last events, oldest first
    pub recent: Vec<Ev>,
}

struct Store {
    cursor: u64,
    lost: u64,
    untracked: u64,
    by: HashMap<u32, Hist>,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

/// Folds the ring into the per-slot histories (O3 workers between builds; `why-tier`).
pub fn drain() {
    let Some(r) = RING.get() else { return };
    let Ok(mut g) = STORE.try_lock() else { return };
    let _k = crate::zone_alloc::kept();
    let st = g.get_or_insert_with(|| Store { cursor: 0, lost: 0, untracked: 0, by: HashMap::new() });
    let mut evs: Vec<Ev> = Vec::new();
    let (c, lost) = r.read(st.cursor, &mut |_, e| evs.push(e));
    st.cursor = c;
    st.lost += lost;
    for e in evs {
        let tracked = st.by.contains_key(&e.slot);
        if !tracked {
            // being armed alone is no decision (every O1 install arms its slot)
            if e.ev == ev::ARM {
                continue;
            }
            if st.by.len() >= MAX_SLOTS {
                st.untracked += 1;
                continue;
            }
        }
        let h = st.by.entry(e.slot).or_default();
        fold(h, e);
    }
}

fn fold(h: &mut Hist, e: Ev) {
    let ms = (e.t / 1_000_000).min(u32::MAX as u64) as u32;
    let k = (e.ev as usize).min(ev::N - 1);
    if h.n[k] == 0 {
        h.first_ms[k] = ms;
    }
    h.n[k] = h.n[k].saturating_add(1);
    h.last_ms[k] = ms;
    if h.recent.len() >= RECENT {
        h.recent.remove(0);
    }
    h.recent.push(e);
}

/// Slot `id`'s history (after a drain), and the log's own losses: (ring entries lost, slots not
/// tracked).
pub fn history(id: u32) -> (Option<Hist>, u64, u64) {
    drain();
    let g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    match g.as_ref() {
        Some(st) => (st.by.get(&id).cloned(), st.lost, st.untracked),
        None => (None, 0, 0),
    }
}

/// The slots first queued for O3 at or after `after_ms` of the run, by that time: the late tier-up
/// that keeps a warm run from settling (run.rs verbose exit line).
pub fn queued_after(after_ms: u32) -> Vec<(u32, Hist)> {
    drain();
    let g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(st) = g.as_ref() else { return Vec::new() };
    let q = ev::QUEUE as usize;
    let mut v: Vec<(u32, Hist)> = st.by.iter().filter(|(_, h)| h.n[q] > 0 && h.first_ms[q] >= after_ms).map(|(&id, h)| (id, h.clone())).collect();
    v.sort_unstable_by_key(|(id, h)| (h.first_ms[q], *id));
    v
}

/// What became of a queued slot, in a word: its O3 code installed, its build dropped or refused, taken by a worker, or still queued.
pub fn outcome(h: &Hist) -> &'static str {
    let n = |e: u8| h.n[e as usize] > 0;
    if n(ev::O3_INSTALLED) {
        "O3"
    } else if n(ev::O3_DROPPED) || n(ev::O3_REFUSED) || n(ev::O3_PANIC) {
        "dropped"
    } else if n(ev::POP) {
        "taken"
    } else {
        "queued"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Armed alone makes no history; being queued does, and arming then counts.
    #[test]
    fn histories_start_at_a_decision() {
        init();
        // a slot of its own each time it runs: a warm rerun in this process finds the histories
        // of the runs before
        static RUNS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let slot = 0x7fff_fff0 - RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        note_arm(slot, ARM_NEW, 0x1000);
        drain();
        assert!(history(slot).0.is_none());
        note(slot, ev::QUEUE, 0, 0, 0);
        drain();
        note_arm(slot, ARM_REARM, 0x2000);
        note(slot, ev::POP, 0, 9000, 0);
        let h = history(slot).0.unwrap();
        assert_eq!(h.n[ev::QUEUE as usize], 1);
        assert_eq!(h.n[ev::ARM as usize], 1);
        assert_eq!(h.recent.len(), 3);
    }
}

/// The words the inspect answer prints for one event (`code` names a code address: tier origin).
pub fn describe(e: &Ev, code: &dyn Fn(u64) -> String) -> String {
    let ms = |ns: u64| format!("{:.1} ms", ns as f64 / 1e6);
    match e.ev {
        ev::ARM => format!("armed on {} ({})", code(e.b), ARM_WHY.get(e.why as usize).unwrap_or(&"?")),
        ev::QUEUE => format!("queued for O3 by {}", Q_WHY.get(e.why as usize).unwrap_or(&"?")),
        ev::POP => format!("taken by an O3 worker ({}) after {} in the queue", Q_WHY.get(e.why as usize).unwrap_or(&"?"), ms(e.a)),
        ev::O3_INSTALLED => format!("O3 code installed ({} build)", ms(e.a)),
        ev::O3_DROPPED => {
            // (the slot changed: the kind of the code that went in, + 1)
            let now = (e.why == DROP_SLOT_CHANGED && e.a != 0).then(|| crate::jit::CodeKind::new(((e.a - 1) & 0xff) as u8, ((e.a - 1) >> 8) as u8));
            format!("O3 build dropped: {}{}", DROP_WHY.get(e.why as usize).unwrap_or(&"?"), now.map_or(String::new(), |k| format!(": now {} code ({})", k.tier_name(), k.origin_name())))
        }
        ev::O3_REFUSED if e.why == REFUSE_TAKE => format!("O3 build not started: {}", describe_take_bail(e)),
        ev::O3_REFUSED => format!("O3 build not started: {}", REFUSE_WHY.get(e.why as usize).unwrap_or(&"?")),
        ev::RETIER => format!("queued to be built again (retier {} of 4)", e.a),
        ev::RETIER_SPENT => "retier refused: its 4 retiers are used up".into(),
        ev::O3_PANIC => "O3 build panicked: O3 dropped for it".into(),
        _ => "?".into(),
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    // the ring stays (its slot numbers are the ended run's): the next run reads from its end
    let cursor = STORE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |st| st.cursor);
    let cursor = RING.get().map_or(0, |r| r.read(cursor, &mut |_, _| {}).0);
    reset(&STORE, Mutex::new(Some(Store { cursor, lost: 0, untracked: 0, by: HashMap::new() })));
}
