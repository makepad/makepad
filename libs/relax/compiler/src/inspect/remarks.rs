//! Optimisation remarks: what the O3 tier decided about a fn and why, recorded at every O3 build
//! (cheap: the inliner's own refusals, kept as fixed-size records) and queryable afterwards
//! (`remarks <fn>`, and `asm` names the reason next to each call it kept). Keyed by slot; a slot's
//! next O3 build replaces its remarks.

use relax_codegen::opt::SiteRemark;
use std::collections::HashMap;

pub static INLINE: relax_session::sync::Mutex<Option<HashMap<u32, Vec<SiteRemark>>>> = relax_session::sync::Mutex::new(None);

static SPILLS: relax_session::sync::Mutex<Option<HashMap<u32, Vec<relax_backend::remark::SpillRemark>>>> = relax_session::sync::Mutex::new(None);

/// The values slot `id`'s last O3 build spilled (the register allocator's choices).
pub fn record_spills(id: u32, v: Vec<relax_backend::remark::SpillRemark>) {
    let _k = crate::zone_alloc::kept();
    // a copy in the kept heap: `v` was built in the O3 job's arena (a shrink moves it only when
    // it has spare capacity; an exact-sized one stayed behind as a job survivor)
    let v = v.to_vec();
    SPILLS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(id, v);
}

/// The spilled values of slot `id`'s last O3 build.
pub fn spills_of(id: u32) -> Vec<relax_backend::remark::SpillRemark> {
    SPILLS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&id).cloned()).unwrap_or_default()
}

/// Usable registers per class on this target (int, float) for the spill remarks' wording.
pub fn usable_regs(flt: bool) -> u32 {
    match (relax_backend::asm::Arch::host(), flt) {
        #[cfg(not(target_arch = "aarch64"))]
        (relax_backend::asm::Arch::X64, false) => 14,
        #[cfg(not(target_arch = "aarch64"))]
        (relax_backend::asm::Arch::X64, true) => 16,
        #[cfg(target_arch = "aarch64")]
        (relax_backend::asm::Arch::Arm64, false) => 27,
        #[cfg(target_arch = "aarch64")]
        (relax_backend::asm::Arch::Arm64, true) => 32,
    }
}

static LOOPS: relax_session::sync::Mutex<Option<HashMap<u32, Vec<relax_backend::remark::LoopRemark>>>> = relax_session::sync::Mutex::new(None);

/// The loops slot `id`'s last O3 build's vectorisers looked at, and how far each got.
pub fn record_loops(id: u32, v: Vec<relax_backend::remark::LoopRemark>) {
    let _k = crate::zone_alloc::kept();
    // a copy in the kept heap: `v` was built in the O3 job's arena (a shrink moves it only when
    // it has spare capacity; an exact-sized one stayed behind as a job survivor)
    let v = v.to_vec();
    LOOPS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(id, v);
}

/// The vectoriser remarks of slot `id`'s last O3 build.
pub fn loops_of(id: u32) -> Vec<relax_backend::remark::LoopRemark> {
    LOOPS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&id).cloned()).unwrap_or_default()
}

static COUNTS: relax_session::sync::Mutex<Option<HashMap<u32, Vec<(u64, u64)>>>> = relax_session::sync::Mutex::new(None);

/// The PGO counts slot `id`'s O3 code was built from: (source position, executions of its block
/// in the counted window), one entry per position and block, sorted by position.
pub fn record_counts(id: u32, f: &relax_backend::rir::Func) {
    let _k = crate::zone_alloc::kept();
    let mut v: Vec<(u64, u64)> = Vec::new();
    for b in f.blocks.iter().filter(|b| b.count >= 0.0) {
        for &p in b.pos.iter().chain(std::iter::once(&b.term_pos)) {
            if p != 0 {
                v.push((p, b.count as u64));
            }
        }
    }
    v.sort_unstable();
    v.dedup_by(|a, b| a.0 == b.0 && {
        b.1 = b.1.max(a.1);
        true
    });
    v.shrink_to_fit();
    COUNTS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(id, v);
}

/// The PGO counts of slot `id`'s last O3 build by position (empty: none).
pub fn counts_of(id: u32) -> Vec<(u64, u64)> {
    COUNTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&id).cloned()).unwrap_or_default()
}

/// The O3 build of slot `id` kept these call sites as calls (its last inlining round).
pub fn record_inline(id: u32, v: Vec<SiteRemark>) {
    let _k = crate::zone_alloc::kept();
    // a copy in the kept heap: `v` was built in the O3 job's arena (a shrink moves it only when
    // it has spare capacity; an exact-sized one stayed behind as a job survivor)
    let v = v.to_vec();
    let mut g = INLINE.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    m.insert(id, v);
}

/// The kept call sites of slot `id`'s last O3 build.
pub fn inline_of(id: u32) -> Vec<SiteRemark> {
    INLINE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&id).cloned()).unwrap_or_default()
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&INLINE, relax_session::sync::Mutex::new(None));
    reset(&SPILLS, relax_session::sync::Mutex::new(None));
    reset(&LOOPS, relax_session::sync::Mutex::new(None));
    reset(&COUNTS, relax_session::sync::Mutex::new(None));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_remarks_never_retain_burst_arena_buffers() {
        let test_slot = u32::MAX - 17;
        let _comp = crate::zone_alloc::compiler();
        {
            let _job = crate::zone_alloc::job("test-remarks", true);
            // Exact power-of-two capacity (`len == cap`), where `Vec::shrink_to_fit` is a no-op.
            let mut inlines = Vec::with_capacity(4);
            for i in 0..4u32 {
                inlines.push(SiteRemark { pos: i as u64, callee: i, why: 1, hot: false, size: 10, a: 0, b: 0 });
            }
            assert_eq!(inlines.len(), inlines.capacity());
            record_inline(test_slot, inlines);

            let mut spills = Vec::with_capacity(4);
            for i in 0..4u32 {
                spills.push(relax_backend::remark::SpillRemark { pos: i as u64, flt: false, uses: 1, calls: 0, pressure: 4, span: 8 });
            }
            assert_eq!(spills.len(), spills.capacity());
            record_spills(test_slot, spills);

            let mut loops = Vec::with_capacity(4);
            for i in 0..4u32 {
                loops.push(relax_backend::remark::LoopRemark { pos: i as u64, pass: "test", stage: 1, done: true, reason: "" });
            }
            assert_eq!(loops.len(), loops.capacity());
            record_loops(test_slot, loops);
        }

        {
            let g = INLINE.lock().unwrap_or_else(|e| e.into_inner());
            let v = g.as_ref().and_then(|m| m.get(&test_slot)).expect("inline remarks recorded");
            assert_eq!(v.len(), 4);
            assert!(!crate::zone_alloc::burst_owns(v.as_ptr() as *const u8), "INLINE retained a burst arena buffer");
        }
        {
            let g = SPILLS.lock().unwrap_or_else(|e| e.into_inner());
            let v = g.as_ref().and_then(|m| m.get(&test_slot)).expect("spill remarks recorded");
            assert_eq!(v.len(), 4);
            assert!(!crate::zone_alloc::burst_owns(v.as_ptr() as *const u8), "SPILLS retained a burst arena buffer");
        }
        {
            let g = LOOPS.lock().unwrap_or_else(|e| e.into_inner());
            let v = g.as_ref().and_then(|m| m.get(&test_slot)).expect("loop remarks recorded");
            assert_eq!(v.len(), 4);
            assert!(!crate::zone_alloc::burst_owns(v.as_ptr() as *const u8), "LOOPS retained a burst arena buffer");
        }

        // Clean up test slot entries so other tests in the process never observe them.
        if let Some(m) = INLINE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.remove(&test_slot); }
        if let Some(m) = SPILLS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.remove(&test_slot); }
        if let Some(m) = LOOPS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { m.remove(&test_slot); }
    }
}
