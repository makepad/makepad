//! Loop and call counters, execution heat and tier thresholds.

use super::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auxiliary_loop_refills_only_its_own_word() {
        isolated_test!(auxiliary_loop_refills_only_its_own_word);
        let src = "#![no_std] pub fn body() {}";
        let (mut resident, slots) = crate::jit::tests::unit_of("loop_resident", src, &["body"], false);
        let (prog, tcx, defs) = crate::jit::tests::program_of("loop_aux", src, &["body"], crate::Session::default());
        let mut child = Unit::new_aux(prog, tcx, 0);
        let id = owner::call(owner::Class::Program, || child.fn_id(FnKey::Inst(defs[0], Vec::new())));
        assert_eq!(id, slots[0]);
        let up = &mut *child as *mut Unit;
        TIER_UNIT.store(&mut *resident, Ordering::Release);
        let sym = loop_hot_sym(&child);
        assert_eq!(child.syms.value(sym), rt_aux_loop as *const () as usize as u64);
        // SAFETY: this test owns both allocated slot tables through retirement.
        unsafe {
            let own = &*tier_rec(&child.slots, id).add(8);
            let other = &*tier_rec(&resident.slots, id).add(8);
            own.store(0, Ordering::Relaxed);
            other.store(37, Ordering::Relaxed);
            let previous = CUR_UNIT.replace(up);
            rt_aux_loop(resident.slots.tier(id) + TIER_LOOP);
            assert_eq!(own.load(Ordering::Relaxed), 0);
            rt_aux_loop(child.slots.tier(id) + TIER_LOOP);
            CUR_UNIT.set(previous);
            assert!(own.load(Ordering::Relaxed) > 0);
            assert_eq!(other.load(Ordering::Relaxed), 37);
            retire_unit(up);
        }
        drop(child);
        let resident_sym = loop_hot_sym(&resident);
        assert_eq!(resident.syms.value(resident_sym), rt_loop_hot as *const () as usize as u64);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }
}

pub(super) fn trace_build(u: &Unit, id: u32, what: &str, build_ns: u64) {
    let (why, at) = TRACE_WHY.lock().unwrap().remove(&id).unwrap_or((255, 0));
    let n = {
        let _k = crate::zone_alloc::kept();
        let mut b = TRACE_BUILDS.lock().unwrap();
        let n = b.entry(id).or_insert(0);
        *n += 1;
        *n
    };
    let now = wall_ns();
    eprintln!(
        "O3b @{:.3} #{} {} {} build#{} why={} waited={:.0}ms build={:.1}ms q={}",
        now as f64 / 1e9,
        id,
        u.fns[id as usize].name(),
        what,
        n,
        Q_WHY.get(why as usize).copied().unwrap_or("?"),
        now.saturating_sub(at) as f64 / 1e6,
        build_ns as f64 / 1e6,
        queue::tiers().len()
    );
}

/// Queues slot `id`'s O3 build if it runs and none was queued for its code.
/// Owner thread (unit lock held).
pub(super) unsafe fn queue_now(u: &Unit, id: u32, why: u8) -> bool {
    if matches!(*u.fns[id as usize].key(), FnKey::Ctfe(_)) { return false; }
    // A marked build cannot improve an existing O3 baseline.
    if why == Q_MARKED && u.fns[id as usize].is_o3_baseline(Ordering::Acquire) { return false; }
    if u.immutable_dispatch() && u.pool_incumbent(id).is_some_and(|v|
        v.capped || v.rank.is_baseline_o3())
    {
        return false;
    }
    let state = &*tier_rec(&u.slots, id).add(3);
    if state.compare_exchange(T_COUNTING, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_err() { return false; }
    TIER_QUEUED.fetch_add(1, Ordering::Relaxed);
    tier_push(id, why);
    queue::start();
    true
}

/// The loop counter of slot `id` (its tier record's back-edge word), as the symbol its code names it by.
pub(crate) fn loop_counter_sym(u: &Unit, id: u32) -> relax_backend::rir::Sym {
    let addr = if u.cache_target_only { 0 } else { u.slots.tier(id) + TIER_LOOP };
    u.syms.intern(crate::syms::SymKind::TierRec(id), addr)
}

/// Slots of key `key` can be queued for O3: an instance that is not
/// a foreign fn, a closure, a sandbox twin of a base, an unverified-mode twin (SPEC-V: twins tier
/// up too, Unit::o3_allowed). Not shims and glue. (The startup image decides by the key's first
/// byte before it decodes: cache::KeyKind::counted.)
pub(crate) fn counted_key(u: &Unit, key: &FnKey) -> bool {
    match key {
        FnKey::Inst(d, _) => u.prog.def(*d).kind != DefKind::ForeignFn,
        FnKey::Closure(..) | FnKey::Plain(_) => true,
        FnKey::Sandbox(base) => *base != u32::MAX,
        FnKey::Ctfe(_) => false,
        FnKey::Shim(_) | FnKey::Glue(..) => false,
    }
}

/// The symbol JIT code calls when a loop counter runs out (interned on first use, also by a warm
/// start's link: lower::intern_lazy_rt). A cached body can carry loop counters into an auxiliary
/// unit, whose slots are its own.
pub(crate) fn loop_hot_sym(u: &Unit) -> relax_backend::rir::Sym {
    let at = if u.aux { rt_aux_loop as *const () } else { rt_loop_hot as *const () };
    u.syms.intern(crate::syms::SymKind::Rt("loop_hot"), at as usize as u64)
}

rt_fn! {
/// Refill the owning slot without consulting the resident unit.
fn rt_aux_loop(counter: u64) {
    let _keep = os::proc::KeepLastError::new();
    // SAFETY: the JIT call pins the current unit and its slot records.
    unsafe {
        let Some(u) = cur_unit().as_ref().filter(|u| u.aux) else { return };
        let Some((id, TIER_LOOP)) = u.slots.find(3, counter) else { return };
        if (id as usize) < u.fns.len() { u.reset_pool_loop(id, true); }
    }
}
}

rt_fn! {
/// A slot's loop word ran out: linked code that decrements it gets its whole budget again. Nothing
/// is queued from here (atomics only, no unit lock).
pub(super) fn rt_loop_hot(counter: u64) {
    let _keep = os::proc::KeepLastError::new();
    let active = TIER_UNIT.load(Ordering::Acquire);
    let up = if active.is_null() { cur_unit() } else { active };
    // SAFETY: the JIT call keeps its unit and resident slot records alive.
    unsafe {
        let Some(u) = up.as_ref() else { return };
        let Some((id, TIER_LOOP)) = u.slots.find(3, counter) else { return };
        if (id as usize) < u.fns.len() { u.reset_pool_loop(id, true); }
    }
}
}

/// Per-slot record at `SlotTable::tier(slot)`, by word: 1 the slot's running code, 3 its state (0,
/// T_COUNTING, T_QUEUED), 5 the code's bytes | flags, 8 the loop word. The others are unused.
pub(super) const TIER_REC: usize = 112;

/// the loop counter's offset in the tier record (word 8)
pub(super) const TIER_LOOP: u64 = 64;

/// Cost units per call of the O3 threshold (tier_threshold): RELAX_O3_CALLS x this per second.
pub(super) const O3_CALL_UNITS: u64 = 20;

/// The half-life the threshold's rate converges over (tier_threshold).
pub(super) const COST_HALF_LIFE_NS: f64 = 2e9;

/// The JIT's compile jobs running now on its pool workers (O3, spec / reach, check; not
/// the tick) and its demand compiles: atomics only, read by the background type check's spare-core
/// admission (typeck_bg::admit_with).
pub(crate) fn active_compile_jobs_approx() -> usize {
    let r = queue::running();
    r[queue::O3] + r[queue::SPEC] + r[queue::CHECK] + DEMAND_COMPILES.load(Ordering::Relaxed) as usize
}

/// One scan's view for the queue's order: the tiering unit (None: there is none) and wall_ns.
#[derive(Clone, Copy)]
pub(super) struct HeatNow {
    pub(super) hu: Option<&'static Unit>,
    pub(super) wall: u64,
}

impl HeatNow {
    pub(super) fn take() -> Self {
        // SAFETY: the tiering unit outlives the workers that read it.
        HeatNow { hu: unsafe { TIER_UNIT.load(Ordering::Acquire).as_ref() }, wall: wall_ns() }
    }

    /// Roughly how many instructions a build of the tiering unit's slot `id` compiles (its running
    /// code's bytes / 4; 0 unknown).
    pub(super) fn insts(&self, id: u32) -> u64 {
        match self.hu {
            Some(u) if (id as usize) < u.fns.len() => unsafe { ((*tier_rec(&u.slots, id).add(5)).load(Ordering::Relaxed) & CODE_BYTES) / 4 },
            _ => 0,
        }
    }
}

/// The O3 threshold for RELAX_O3_CALLS = `calls`: the cost a steady rate of `calls` x
/// O3_CALL_UNITS per second converges on (COST_HALF_LIFE_NS).
pub(super) fn tier_threshold(calls: u64) -> u64 {
    ((calls.saturating_mul(O3_CALL_UNITS) as f64 * COST_HALF_LIFE_NS / 1e9 / std::f64::consts::LN_2) as u64).max(1)
}
