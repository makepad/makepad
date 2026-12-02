use super::*;

#[test]
fn run_ahead_o3_waits_while_the_program_computes() {
    isolated_test!(run_ahead_o3_waits_while_the_program_computes);
    const MS: u64 = 1_000_000;
    let mut load = AheadLoad::new(0, 0, 0);
    assert!(load.sample(10 * MS, 0, 0), "nothing known yet");
    assert!(!load.sample(20 * MS, MS, 0), "an idle process");
    assert!(!load.sample(120 * MS, 121 * MS, 100 * MS), "only this thread computed, and its owner requests");
    assert!(load.sample(220 * MS, 321 * MS, 200 * MS), "a core beside it");
    assert!(load.sample(230 * MS, 321 * MS, 200 * MS), "until a whole span says otherwise");
    assert!(!load.sample(240 * MS, 322 * MS, 200 * MS), "and idle again");
}

#[test]
fn run_ahead_o3_threads_share_one_view_of_the_load() {
    isolated_test!(run_ahead_o3_threads_share_one_view_of_the_load);
    assert_eq!((ahead_o3_width(2, 0), ahead_o3_width(8, 0), ahead_o3_width(64, 0), ahead_o3_width(64, 1)), (2, 4, 6, 1), "half the cores, two to six, or as asked");
    const MS: u64 = 1_000_000;
    // four threads at work: their time together is theirs, whatever one of them used
    let mut load = AheadLoad::new(0, 0, 0);
    assert!(!load.sample(100 * MS, 410 * MS, 400 * MS), "all of it these threads' and the owner's");
    assert!(!load.sample(200 * MS, 870 * MS, 800 * MS), "0.6 of a core beside four builds");
    assert!(load.sample(300 * MS, 1331 * MS, 1200 * MS), "more than that: all give way");
}

#[test]
fn a_verdict_that_is_coming_keeps_the_first_o3_worker_polling() {
    isolated_test!(a_verdict_that_is_coming_keeps_the_first_o3_worker_polling);
    assert_eq!(tick_delay_for(false, true, || false), W0_IDLE, "idle with nothing to come");
    assert_eq!(tick_delay_for(false, true, || true), TIER1_POLL, "idle while the checker works: its verdicts are acted on within a poll");
    assert_eq!(tick_delay_for(false, false, || false), TIER1_POLL);
    assert_eq!(tick_delay_for(true, true, || false), PGO_POLL, "an open counting window");
    // a slot flagged unverified, or a build that waits for a verdict, ends the idle polls at once
    W0_IDLING.store(true, Ordering::SeqCst);
    await_verdict(0, Await::O2);
    assert!(!W0_IDLING.load(Ordering::SeqCst), "a waiting promotion wakes the idle worker");
}

#[test]
fn run_ahead_o3_stops_at_the_memory_the_machine_allows_and_is_off_unless_asked() {
    isolated_test!(run_ahead_o3_stops_at_the_memory_the_machine_allows_and_is_off_unless_asked);
    const G: u64 = 1 << 30;
    assert!(!ahead_o3_ram_full(G, G + compile_settle_growth(16 * G), 16 * G), "up to the bound");
    assert!(ahead_o3_ram_full(G, G + compile_settle_growth(16 * G) + 1, 16 * G), "past it");
    assert!(!ahead_o3_ram_full(4 * G, G, 16 * G), "a resident set that shrank");
    assert!(!crate::options::RuntimeOptions::default().ahead_o3, "off by default");
    assert_eq!(ahead_o3_line(), None, "and says nothing");
    unsafe { ahead_o3_tick(std::ptr::null_mut()) };
    assert!(AHEAD_O3.lock().unwrap().is_none(), "no unit: nothing");
    set_ahead_o3(true);
    assert!(ahead_o3_line().is_some_and(|l| l.starts_with("ahead_o3_queued=0 ahead_o3_compiled=0 ahead_o3_cached=0 ") && l.ends_with("ahead_o3_used=0")));
    set_ahead_o3(false);
}

fn synthetic_rir(name: &str, inst_count: usize) -> relax_backend::rir::Func {
    use relax_backend::rir::{Cls, Func, Inst, Term};
    let mut f = Func::new(name.to_string(), 0);
    let b = f.block() as usize;
    let mut insts = Vec::with_capacity(inst_count);
    let mut last = f.vreg(Cls::I);
    insts.push(Inst::Iconst(last, 1));
    for i in 1..inst_count {
        let v = f.vreg(Cls::I);
        insts.push(Inst::Iconst(v, i as i64));
        last = v;
    }
    f.blocks[b].pos = vec![0; insts.len()];
    f.blocks[b].insts = insts;
    f.blocks[b].term = Term::Ret(vec![last]);
    f.rets = vec![Cls::I];
    f
}

fn synthetic_prep_entry(slot: u32, inst_count: usize) -> (std::sync::Arc<PrepShared>, std::sync::Arc<Prepared>) {
    let raw = synthetic_rir(&format!("raw_{slot}"), inst_count);
    let priced = synthetic_rir(&format!("priced_{slot}"), inst_count);
    let prep = std::sync::Arc::new(Prepared::new(raw, priced, vec![slot + 100]));
    let bodies = vec![(slot, slot as u128 + 1, 0u8)];
    let prepared = Vec::new();
    let singles = Vec::new();
    let nounwind = Vec::new();
    let bytes = prep_shared_entry_bytes(&bodies, &prepared, &singles, &nounwind, Some(&prep));
    let touched = AtomicU64::new(crate::run::PREP_SHARED_EPOCH.fetch_add(1, Ordering::Relaxed) + 1);
    let entry = std::sync::Arc::new(PrepShared {
        env: (0, 0, 0),
        bodies,
        prepared,
        singles,
        body: Some(prep.clone()),
        nounwind,
        bytes,
        touched,
    });
    (entry, prep)
}

#[test]
fn compile_settle_growth_bounds() {
    const G: u64 = 1 << 30;
    assert_eq!(compile_settle_growth(0), 384 << 20);
    assert_eq!(compile_settle_growth(8 * G), 384 << 20);
    assert_eq!(compile_settle_growth(16 * G), 512 << 20);
    assert_eq!(compile_settle_growth(32 * G), 1024 << 20);
    assert_eq!(compile_settle_growth(64 * G), 1024 << 20);
    assert_eq!(compile_settle_growth(128 * G), 1024 << 20);

    // Hard RAM guard pauses only above machine headroom `(ram / 6).clamp(1.5 GB, 4 GB)` or `ram / 2`.
    assert!(!ahead_o3_hard_ram_full(2 * G, 4 * G, 16 * G), "2 GB growth on 16 GB stays under 2.67 GB headroom");
    assert!(ahead_o3_hard_ram_full(2 * G, 5 * G, 16 * G), "3 GB growth on 16 GB exceeds 2.67 GB headroom");
    assert!(ahead_o3_hard_ram_full(7 * G, 8 * G + 1, 16 * G), "exceeding ram/2 pauses even on small delta");
    assert!(!ahead_o3_hard_ram_full(2 * G, 6 * G, 128 * G), "4 GB growth on 128 GB fits headroom");
    assert!(ahead_o3_hard_ram_full(2 * G, 6 * G + 1, 128 * G), "past 4 GB headroom on 128 GB pauses");
}

#[test]
fn prep_shared_byte_cap_evicts_oldest_entries() {
    isolated_test!(prep_shared_byte_cap_evicts_oldest_entries);
    const G: u64 = 1 << 30;
    assert_eq!(prep_shared_cap_for(8 * G, None), 64 << 20);
    assert_eq!(prep_shared_cap_for(16 * G, None), 128 << 20);
    assert_eq!(prep_shared_cap_for(64 * G, None), 192 << 20);
    assert_eq!(prep_shared_cap_for(16 * G, Some(0)), u64::MAX);
    assert_eq!(prep_shared_cap_for(16 * G, Some(96)), 96 << 20);

    // Seed a dead Weak in BODY_STAMPS to confirm eviction prunes dead Weak entries too.
    {
        let ephemeral = std::sync::Arc::new(synthetic_rir("ephemeral", 8));
        let _ = stamp_of(999, &ephemeral);
    }
    assert!(BODY_STAMPS.lock().unwrap().contains_key(&999));

    let (e1, _p1) = synthetic_prep_entry(1, 40);
    let (e2, p2_inflight) = synthetic_prep_entry(2, 40);
    let (e3, _p3) = synthetic_prep_entry(3, 40);
    let (e4, _p4) = synthetic_prep_entry(4, 40);
    let one = e1.bytes;
    assert!(one > 0);
    // Cap allows 3 entries; inserting the 4th triggers eviction to <= 3/4 * cap (~2 entries).
    let cap = one * 3 + one / 2;

    prep_shared_insert(1, e1.clone(), cap);
    prep_shared_insert(2, e2.clone(), cap);
    prep_shared_insert(3, e3.clone(), cap);
    // Touch entry 1 so it is newer than entries 2 and 3.
    let bumped = crate::run::PREP_SHARED_EPOCH.fetch_add(1, Ordering::Relaxed) + 1;
    e1.touched.store(bumped, Ordering::Relaxed);
    assert_eq!(crate::run::PREP_SHARED_BYTES.load(Ordering::Relaxed), e1.bytes + e2.bytes + e3.bytes);

    // Inserting entry 4 exceeds cap: entries 2 and 3 (oldest touched) must be evicted while
    // recently-touched entry 1 and newly-inserted entry 4 remain.
    prep_shared_insert(4, e4.clone(), cap);
    let tracked = crate::run::PREP_SHARED_BYTES.load(Ordering::Relaxed);
    assert!(tracked <= cap, "tracked bytes {tracked} should stay within cap {cap}");
    {
        let g = PREP_SHARED.lock().unwrap();
        assert!(g.contains_key(&1), "recently touched slot 1 must survive LRU eviction");
        assert!(g.contains_key(&4), "newly inserted slot 4 must survive LRU eviction");
        assert!(!g.contains_key(&2), "oldest untouched slot 2 must be evicted");
        assert!(!g.contains_key(&3), "second oldest untouched slot 3 must be evicted");
    }
    // Eviction must be safe for in-flight O3 builds still holding an Arc<Prepared>.
    assert_eq!(p2_inflight.deps, vec![102]);
    // Dead Weak in BODY_STAMPS must have been pruned on eviction.
    assert!(!BODY_STAMPS.lock().unwrap().contains_key(&999), "dead BODY_STAMPS Weak should be pruned on eviction");
}

#[test]
fn counted_copies_byte_cap_prunes_dead_and_evicts_oldest() {
    isolated_test!(counted_copies_byte_cap_prunes_dead_and_evicts_oldest);
    let base_live1 = std::sync::Arc::new(synthetic_rir("live1", 32));
    let base_live2 = std::sync::Arc::new(synthetic_rir("live2", 32));
    let base_live3 = std::sync::Arc::new(synthetic_rir("live3", 32));
    let copy1 = std::sync::Arc::new((*base_live1).clone());
    let copy2 = std::sync::Arc::new((*base_live2).clone());
    let copy3 = std::sync::Arc::new((*base_live3).clone());
    let one = crate::memreport::rir_bytes(&copy1);
    let cap = one * 2 + one / 2;

    {
        let base_dead = std::sync::Arc::new(synthetic_rir("dead", 32));
        let copy_dead = std::sync::Arc::new((*base_dead).clone());
        counted_copies_insert(10, &base_dead, copy_dead, cap);
    }
    counted_copies_insert(11, &base_live1, copy1, cap);
    // Touching cap by inserting live2 should prune dead slot 10 first and keep both live1 and live2.
    counted_copies_insert(12, &base_live2, copy2, cap);
    {
        let g = COUNTED_COPIES.lock().unwrap();
        assert!(!g.contains_key(&10), "dead-Weak counted copy must be pruned first");
        assert!(g.contains_key(&11) && g.contains_key(&12));
    }
    // Inserting live3 exceeds cap with only live bases: oldest live1 is evicted to <= 3/4 * cap.
    counted_copies_insert(13, &base_live3, copy3, cap);
    let tracked = crate::run::COUNTED_COPIES_BYTES.load(Ordering::Relaxed);
    assert!(tracked <= cap, "counted copies tracked bytes {tracked} > cap {cap}");
    let g = COUNTED_COPIES.lock().unwrap();
    assert!(!g.contains_key(&11), "oldest live counted copy must be evicted");
    assert!(g.contains_key(&13), "newest counted copy must stay");
}

#[test]
fn prep_shared_evicted_when_ahead_goes_idle() {
    isolated_test!(prep_shared_evicted_when_ahead_goes_idle);
    let fake_unit = 0x1234usize as *mut Unit;
    let (e1, _) = synthetic_prep_entry(1, 30);
    prep_shared_insert(1, e1, u64::MAX);
    let base = std::sync::Arc::new(synthetic_rir("base", 20));
    let _ = counted_body(2, &base, &[5.0]);
    let _ = stamp_of(2, &base);
    FLAT_NOCAP.lock().unwrap().insert((1, 0), FlatAnswer { epoch: 0, reads: Vec::new(), answer: Some(true) });
    assert!(prep_shared_mem().0 > 0);
    assert!(crate::run::PREP_SHARED_BYTES.load(Ordering::Relaxed) > 0);

    // While a regular O3 tier-up is active, ahead going idle must NOT evict shared preparations.
    TIER_ACTIVE.lock().unwrap().push(77);
    let _active = TierActive(77);
    assert!(!ahead_o3_on_idle(fake_unit), "must not evict memos while a tier-up is active");
    assert!(prep_shared_mem().0 > 0);
    drop(_active);

    // Once all tier-ups are idle, ahead_o3_on_idle drops PREP_SHARED, COUNTED_COPIES, BODY_STAMPS
    // while keeping tiny FLAT_NOCAP summaries.
    assert!(ahead_o3_on_idle(fake_unit), "must evict memos when ahead and tiers are idle");
    assert_eq!(prep_shared_mem(), (0, 0, 0, 0));
    assert_eq!(crate::run::PREP_SHARED_BYTES.load(Ordering::Relaxed), 0);
    assert_eq!(crate::run::COUNTED_COPIES_BYTES.load(Ordering::Relaxed), 0);
    assert!(BODY_STAMPS.lock().unwrap().is_empty());
    assert!(FLAT_NOCAP.lock().unwrap().contains_key(&(1, 0)), "tiny FLAT_NOCAP summaries stay across idle eviction");

    // Repeated idle ticks with no new ahead work must not spam settle/evict.
    assert!(!ahead_o3_on_idle(fake_unit), "second idle tick with no new work should be a no-op");
}

#[test]
fn settle_sweep_drops_uncalled_ahead_standin_rir_while_pinning_queued_callees() {
    isolated_test!(settle_sweep_drops_uncalled_ahead_standin_rir_while_pinning_queued_callees);
    let path = std::env::temp_dir().join(format!("relax-ahead-sweep-{}.rs", std::process::id()));
    std::fs::write(&path, r#"
#[inline(never)] pub fn inline_only(x: i64) -> i64 { let _c = |y: i64| y + 2; x + 2 }
pub fn standin_done(x: i64) -> i64 { let _c = |y: i64| y + 1; inline_only(x) + 1 }
#[inline(never)] pub fn queued_callee(x: i64) -> i64 { x * 3 }
pub fn queued_caller(x: i64) -> i64 { queued_callee(x) + 4 }
"#).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let mut prog = crate::program::Program::new(&session);
    prog.load_crate("ahead_sweep", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let _ = std::fs::remove_file(&path);
    let find = |name: &str| {
        (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == name).unwrap()
    };
    let d_standin = find("standin_done");
    let d_inline = find("inline_only");
    let d_callee = find("queued_callee");
    let d_caller = find("queued_caller");
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;

    let (standin_done, inline_only, queued_callee, queued_caller, saved_calls, saved_refs) = crate::owner::call(crate::owner::Class::Program, || {
        let standin_done = u.fn_id(FnKey::Inst(d_standin, Vec::new()));
        let inline_only = u.fn_id(FnKey::Inst(d_inline, Vec::new()));
        let queued_callee = u.fn_id(FnKey::Inst(d_callee, Vec::new()));
        let queued_caller = u.fn_id(FnKey::Inst(d_caller, Vec::new()));
        for id in [standin_done, inline_only, queued_callee, queued_caller] {
            unsafe { build_rir(up, id) }.unwrap();
            assert!(!u.fns[id as usize].compiled, "none of these slots were called/installed");
            assert!(u.fns[id as usize].rir.is_some());
        }
        assert!(u.fns[queued_caller as usize].rir_refs.contains(&queued_callee));
        assert!(u.fns[standin_done as usize].rir_refs.contains(&inline_only));
        (
            standin_done,
            inline_only,
            queued_callee,
            queued_caller,
            u.fns[standin_done as usize].calls.clone(),
            u.fns[standin_done as usize].rir_refs.clone(),
        )
    });

    // Mark run-ahead O3 active with `standin_done` finished in `standins` and `queued_caller` still queued.
    AHEAD_O3_STATS[AO_QUEUED].store(2, Ordering::Relaxed);
    with_ahead_o3(up, |a| {
        a.standins.insert(standin_done, (0x1000, 0));
        a.queues[0].push_back(queued_caller);
    });

    let mut drops = crate::owner::call(crate::owner::Class::Program, || unsafe { settle_drop(up) });
    drops.release();

    crate::owner::call(crate::owner::Class::Program, || {
        assert!(u.fns[standin_done as usize].rir.is_none(), "completed uncalled ahead stand-in RIR must be evicted");
        assert!(u.fns[standin_done as usize].normal_rir.is_none() && u.fns[standin_done as usize].lowering.is_none());
        assert!(!u.bodies.contains_key(&standin_done), "completed uncalled ahead stand-in body must be evicted");
        assert!(u.fns[inline_only as usize].rir.is_none(), "unpinned uncalled inline-only RIR must be evicted");
        assert!(!u.bodies.contains_key(&inline_only));
        assert!(u.fns[queued_caller as usize].rir.is_some(), "queued ahead caller must stay pinned");
        assert!(u.fns[queued_callee as usize].rir.is_some(), "transitive rir_ref callee of queued ahead caller must stay pinned");
        assert_eq!(u.fns[standin_done as usize].calls, saved_calls, "calls must survive RIR eviction");
        assert_eq!(u.fns[standin_done as usize].rir_refs, saved_refs, "rir_refs must survive RIR eviction");
        // Verify on-demand rebuild still works cleanly after uncalled-slot eviction.
        unsafe { build_rir(up, standin_done) }.unwrap();
        assert!(u.fns[standin_done as usize].rir.is_some(), "build_rir must cleanly rebuild evicted uncalled slot");
    });

    // Once queued_caller leaves the ahead queue, both queued_caller and queued_callee are evicted too.
    with_ahead_o3(up, |a| { a.queues[0].clear(); });
    let mut drops2 = crate::owner::call(crate::owner::Class::Program, || unsafe { settle_drop(up) });
    drops2.release();
    crate::owner::call(crate::owner::Class::Program, || {
        assert!(u.fns[queued_caller as usize].rir.is_none());
        assert!(u.fns[queued_callee as usize].rir.is_none());
        assert!(u.fns[standin_done as usize].rir.is_none());
    });
    drop(u);
}

#[test]
fn ahead_load_ignores_compiler_background_threads_and_yields_for_foreground() {
    isolated_test!(ahead_load_ignores_compiler_background_threads_and_yields_for_foreground);
    const MS: u64 = 1_000_000;
    let owner_tid = 200u64;
    let ahead_tids = [300u64, 301, 302, 303, 304, 305];
    let mut load = AheadLoad::new(0, 0, 0);

    // Initial seed sample (before a span has elapsed): returns busy=true until first span completes.
    let t0 = [
        (100, "main", 50 * MS),
        (101, "metal-render", 20 * MS),
        (owner_tid, "run-owner", 100 * MS),
        (300, "run-ahead-o3-0", 10 * MS),
        (301, "run-ahead-o3-1", 10 * MS),
        (400, "run-jit-0", 80 * MS),
        (401, "run-settle-spill", 40 * MS),
        (402, "run-cache-write", 30 * MS),
        (403, "run-app-check", 90 * MS),
        (404, "gandalf-0", 60 * MS),
    ];
    assert!(load.sample_thread_list(0, &t0, owner_tid, &ahead_tids), "initial seed window starts busy");

    // 100 ms later: compiler/runtime background threads burn 10+ cores and run-settle-spill exits,
    // while foreground threads (main + metal-render) are idle (5 ms total < 60 ms).
    let t1 = [
        (100, "main", 53 * MS),
        (101, "metal-render", 22 * MS),
        (owner_tid, "run-owner", 180 * MS),
        (300, "run-ahead-o3-0", 110 * MS),
        (301, "run-ahead-o3-1", 110 * MS),
        (400, "run-jit-0", 280 * MS),
        // 401 (run-settle-spill) exited!
        (402, "run-cache-write", 130 * MS),
        (403, "run-app-check", 290 * MS),
        (404, "gandalf-0", 260 * MS),
        (405, "run-solver-free", 95 * MS),
    ];
    assert!(!load.sample_thread_list(100 * MS, &t1, owner_tid, &ahead_tids), "busy compiler/runtime background threads must NOT cause false-positive yields");

    // 100 ms later: foreground UI/render thread computes for 70 ms (> 60 ms = 3/5 of 100 ms): must yield!
    let t2 = [
        (100, "main", 123 * MS),
        (101, "metal-render", 22 * MS),
        (owner_tid, "run-owner", 200 * MS),
        (300, "run-ahead-o3-0", 210 * MS),
        (301, "run-ahead-o3-1", 210 * MS),
    ];
    assert!(load.sample_thread_list(200 * MS, &t2, owner_tid, &ahead_tids), "busy foreground main thread must trigger yield");

    // 100 ms later: foreground goes idle again while run-jit + gandalf run heavy checks: resumes!
    let t3 = [
        (100, "main", 125 * MS),
        (101, "metal-render", 23 * MS),
        (owner_tid, "run-owner", 240 * MS),
        (400, "run-jit-0", 380 * MS),
        (404, "gandalf-0", 360 * MS),
    ];
    assert!(!load.sample_thread_list(300 * MS, &t3, owner_tid, &ahead_tids), "once foreground idles, background compiler threads must not block resume");
}

#[test]
fn app_check_early_settle_retires_type_side() {
    isolated_test!(app_check_early_settle_retires_type_side);
    let path = std::env::temp_dir().join(format!("relax-appcheck-settle-{}.rs", std::process::id()));
    std::fs::write(&path, r#"
pub fn alpha(x: i32) -> i32 { x + 1 }
pub fn beta(x: i32) -> i32 { alpha(x) * 2 }
"#).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let mut prog = crate::program::Program::new(&session);
    prog.load_crate("appcheck_settle", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let _ = std::fs::remove_file(&path);
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;

    // Populate typeck queries as app check does.
    for d in (0..u.prog.defs.len() as u32).map(DefId) {
        if matches!(u.prog.def(d).kind, DefKind::Fn) {
            let _ = u.tcx.typeck(&u.prog, d);
        }
    }
    // While a collected capture is running, retire_app_check must defer cleanly without blocking it.
    {
        let _cap = crate::run::CaptureLive::enter();
        assert_eq!(crate::run::retire_app_check(up, false), None, "must give way while capture_running()");
    }
    // Once capture finishes, retire_app_check retires the cached typeck queries immediately.
    let retired = crate::run::retire_app_check(up, false).expect("early app-check retire should succeed");
    assert!(retired.0 >= 2, "expected checked body queries to be retired, got {retired:?}");
    drop(u);
}

const STANDIN_CACHE_SRC: &str = r#"
pub fn inner(x: u64) -> u64 { x.rotate_left(7) ^ 0x9e37 }
#[inline(never)] pub fn heavy(n: u64) -> u64 { let mut t = 0u64; let mut i = 0; while i < n { t = t.wrapping_mul(31).wrapping_add(inner(i)); i += 1; } t }
#[inline(never)] pub fn root(n: u64) -> u64 { if n == 0 { 1 } else { heavy(n) } }
pub fn go_into(io: *mut [u64; 3]) { unsafe { (*io)[1] = root((*io)[0]) } }
"#;

fn standin_cache_want(n: u64, add: u64) -> u64 {
    (0..n).fold(0u64, |t, i| t.wrapping_mul(31).wrapping_add((i.rotate_left(7) ^ 0x9e37).wrapping_add(add)))
}

struct StandinCacheFixture {
    u: Box<Unit>,
}

impl StandinCacheFixture {
    fn open(dir: &std::path::Path, src: &str) -> Self {
        crate::borrowck::lazy::disable_gandalf();
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
        let src_dir = dir.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let path = src_dir.join("lib.rs");
        std::fs::write(&path, src).unwrap();
        let mut session = crate::Session::default();
        session.options.tyck_ahead = false;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "standin_cache_fixture", false).unwrap();
        crate::layout::set_root_crate(krate);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };
        crate::owner::call(crate::owner::Class::Program, || unsafe { test_open_cache(up) });
        Self { u }
    }

    fn up(&self) -> *mut Unit {
        &*self.u as *const Unit as *mut Unit
    }

    fn slot(&mut self, name: &str) -> u32 {
        let up = self.up();
        let full = format!("standin_cache_fixture::{name}");
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            let d = (0..u.prog.defs.len() as u32)
                .map(DefId)
                .find(|&d| matches!(u.prog.def(d).kind, DefKind::Fn) && u.prog.def_path(d) == full)
                .unwrap_or_else(|| panic!("no fn {full}"));
            u.fn_id(FnKey::Inst(d, Vec::new()))
        })
    }

    fn call(&mut self, name: &str, mut io: [u64; 3]) -> [u64; 3] {
        let id = self.slot(name);
        let up = self.up();
        let entry = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).entry(id) });
        unsafe { call_jit(up, entry, &mut io as *mut [u64; 3] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        io
    }
}

fn run_standin_cache_phases(test_path: &str, phase_env: &str, dir_env: &str, phases: &[&str]) -> Option<(String, std::path::PathBuf)> {
    if let Ok(phase) = std::env::var(phase_env) {
        let dir = std::path::PathBuf::from(std::env::var_os(dir_env).unwrap());
        return Some((phase, dir));
    }
    let dir = std::env::temp_dir().join(format!("relax-standin-cache-{}-{}", test_path.rsplit("::").next().unwrap_or("test"), std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for phase in phases {
        let output = crate::test_child::output(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test_path, "--nocapture", "--test-threads=1"])
                .env(phase_env, phase)
                .env(dir_env, &dir)
                .env("RELAX_SPEC", "0"),
        );
        assert!(
            output.status.success(),
            "{phase}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    None
}

#[test]
fn ahead_o3_standin_persists_to_cache_and_upgrades_on_hot_call() {
    let Some((phase, dir)) = run_standin_cache_phases(
        "jit::ahead_o3_tests::ahead_o3_standin_persists_to_cache_and_upgrades_on_hot_call",
        "RELAX_STANDIN_PERSIST_PHASE",
        "RELAX_STANDIN_PERSIST_DIR",
        &["cold", "warm_link", "warm_hot", "warm_full"],
    ) else { return };

    let mut x = StandinCacheFixture::open(&dir, STANDIN_CACHE_SRC);
    let up = x.up();
    assert_eq!(x.call("go_into", [0, 0, 0])[1], 1);
    let heavy = x.slot("heavy");

    match phase.as_str() {
        "cold" => {
            // Cold `--ahead` compiles uncalled `heavy` as a stand-in and persists it to disk.
            unsafe { ahead_o3_drain(up) };
            let stats = ahead_o3_stats();
            assert!(stats[AO_COMPILED] >= 1 && stats[AO_CACHED] == 0, "cold should compile stand-in: {stats:?}");
            assert!(unsafe { ahead_o3_standin(up, heavy) }.is_some(), "cold stand-in ready in RAM");
            assert!(!x.u.fns[heavy as usize].compiled, "heavy was never called in cold run");
            crate::owner::call(crate::owner::Class::Program, || unsafe {
                if let Some(c) = (*up).cache.as_mut() {
                    c.record_ahead_persisted(crate::layout::root_crate());
                }
            });
            let written = crate::owner::call(crate::owner::Class::Program, || unsafe { test_write_cache(up) });
            assert!(written > 0, "stand-in build must be written to disk cache");
        }
        "warm_link" => {
            // Warm launch sees stored entry (for `--ahead`) and `warm_ahead_boot == true`, while
            // `has_run_entry` / `ran_before` still report false so speculative stand-ins never
            // masquerade as previously executed code.
            let (stored, ran, warm_ahead) = crate::owner::call(crate::owner::Class::Program, || unsafe {
                ((*up).has_stored_entry(heavy), (*up).has_run_entry(heavy), (*up).cache.as_ref().is_some_and(|c| c.warm_ahead_boot))
            });
            assert!(stored, "persisted stand-in must be visible to has_stored_entry");
            assert!(!ran, "provisional stand-in must not count as ran_before / has_run_entry");
            assert!(warm_ahead, "completed cold `--ahead` pass must latch warm_ahead_boot on warm open");
            unsafe { ahead_o3_drain(up) };
            let stats = ahead_o3_stats();
            assert!(stats[AO_CACHED] >= 1 && stats[AO_COMPILED] == 0, "warm `--ahead` must hit cache with zero recompilation: {stats:?}");
            assert!(unsafe { ahead_o3_standin(up, heavy) }.is_none(), "linked ahead without building a fresh stand-in");
            let f = &x.u.fns[heavy as usize];
            assert!(!f.compiled && !f.o3.load(Ordering::Relaxed) && f.rir.is_none(), "not installed, not full O3, never lowered");
            assert!(
                f.spec.as_ref().is_some_and(|s| s.deferred.as_ref().is_some_and(|d| d.tier1.is_none() && d.o2 && d.provisional.is_none())),
                "linked stand-in waits as LinkedAhead with o2=true, tier1=None, provisional=None"
            );
            let linked_as_standin = crate::owner::call(crate::owner::Class::Program, || unsafe {
                (*up).cache.as_ref().is_some_and(|c| c.standin_o3_linked.contains(&heavy))
            });
            assert!(linked_as_standin, "cache records heavy in standin_o3_linked");
        }
        "warm_hot" => {
            // Executing a cached stand-in hot keeps its call counter armed (`T_COUNTING`),
            // promotes it to full PGO O3, and replaces the provisional cache entry with full O3.
            unsafe { ahead_o3_drain(up) };
            let stats = ahead_o3_stats();
            assert!(stats[AO_CACHED] >= 1 && stats[AO_COMPILED] == 0, "warm_hot links cached stand-in: {stats:?}");
            assert_eq!(x.call("go_into", [500, 0, 0])[1], standin_cache_want(500, 0));
            let (tier_state, verdict_opt, is_o3) = crate::owner::call(crate::owner::Class::Program, || unsafe {
                let u = &*up;
                let st = (*tier_rec(&u.slots, heavy).add(3)).load(Ordering::Relaxed);
                let v = u.cache.as_ref().and_then(|c| c.tier_verdict(heavy));
                (st, v, u.fns[heavy as usize].o3.load(Ordering::Relaxed))
            });
            assert!(!is_o3, "provisional stand-in is not yet full PGO O3");
            assert!(verdict_opt.is_none(), "unparked stand-in returns None verdict so count_stub stays armed");
            assert_eq!(tier_state, T_COUNTING, "cached stand-in must remain T_COUNTING for PGO promotion");
            assert!(unsafe { counted_build(up, heavy, false) }, "heavy gets counted build");
            assert_eq!(x.call("go_into", [500, 0, 0])[1], standin_cache_want(500, 0));
            assert!(unsafe { compile_tier1(up, heavy) }, "heavy promotes to full PGO O3");
            assert!(x.u.fns[heavy as usize].o3.load(Ordering::Relaxed), "heavy now runs full PGO O3");
            assert_eq!(x.call("go_into", [500, 0, 0])[1], standin_cache_want(500, 0));
            let written = crate::owner::call(crate::owner::Class::Program, || unsafe { test_write_cache(up) });
            assert!(written > 0, "full PGO O3 replacement must write to disk");
        }
        "warm_full" => {
            // Next warm launch sees full PGO O3 (`has_run_entry == true`, `tier1.is_some()`).
            let ran = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).has_run_entry(heavy) });
            assert!(ran, "upgraded full PGO O3 entry must report has_run_entry == true");
            unsafe { ahead_o3_drain(up) };
            let stats = ahead_o3_stats();
            assert!(stats[AO_CACHED] >= 1 && stats[AO_COMPILED] == 0, "warm_full links full O3 without compiling: {stats:?}");
            let f = &x.u.fns[heavy as usize];
            assert!(
                f.spec.as_ref().is_some_and(|s| s.deferred.as_ref().is_some_and(|d| d.tier1.is_some())),
                "upgraded disk entry must link as full PGO O3 (tier1.is_some())"
            );
            let linked_as_standin = crate::owner::call(crate::owner::Class::Program, || unsafe {
                (*up).cache.as_ref().is_some_and(|c| c.standin_o3_linked.contains(&heavy))
            });
            assert!(!linked_as_standin, "full PGO O3 entry must not be tagged as standin_o3_linked");
            assert_eq!(x.call("go_into", [500, 0, 0])[1], standin_cache_want(500, 0));
            assert!(x.u.fns[heavy as usize].o3.load(Ordering::Relaxed), "first call installs full PGO O3");
        }
        other => panic!("unexpected phase {other}"),
    }
    std::mem::forget(x.u);
}

#[test]
fn ahead_o3_standin_never_downgrades_full_pgo_o3_entry() {
    let Some((phase, dir)) = run_standin_cache_phases(
        "jit::ahead_o3_tests::ahead_o3_standin_never_downgrades_full_pgo_o3_entry",
        "RELAX_STANDIN_PROTECT_PHASE",
        "RELAX_STANDIN_PROTECT_DIR",
        &["cold_full", "warm_protect", "verify_full"],
    ) else { return };

    let mut x = StandinCacheFixture::open(&dir, STANDIN_CACHE_SRC);
    let up = x.up();
    let heavy = x.slot("heavy");

    match phase.as_str() {
        "cold_full" => {
            assert_eq!(x.call("go_into", [500, 0, 0])[1], standin_cache_want(500, 0));
            assert!(unsafe { counted_build(up, heavy, false) });
            assert_eq!(x.call("go_into", [500, 0, 0])[1], standin_cache_want(500, 0));
            assert!(unsafe { compile_tier1(up, heavy) });
            assert!(x.u.fns[heavy as usize].o3.load(Ordering::Relaxed));
            assert!(crate::owner::call(crate::owner::Class::Program, || unsafe { test_write_cache(up) }) > 0);
        }
        "warm_protect" => {
            // Even if a provisional stand-in record is explicitly deferred for a slot that already
            // has a full PGO O3 entry on disk, `record_entry` must keep the full O3 entry intact.
            let (rank_before, rank_after, written) = crate::owner::call(crate::owner::Class::Program, || unsafe {
                let u = &mut *up;
                let mut c = u.cache.take().unwrap();
                let before = c.slot_entry_rank(u, heavy);
                let digest = crate::gate::of_func(&synthetic_rir("heavy_dummy", 1));
                let p = c.defer_record_o3_standin(u, heavy, &[0x90; 16], &[], &[], &[], &[], digest);
                u.cache = Some(c);
                if let Some(p) = p {
                    u.defer_cache_record(p);
                }
                let written = test_write_cache(up);
                let mut c = u.cache.take().unwrap();
                let after = c.slot_entry_rank(u, heavy);
                u.cache = Some(c);
                (before, after, written)
            });
            assert_eq!(rank_before, Some(Some(7)), "cold_full wrote full PGO O3 (rank 7)");
            assert_eq!(rank_after, Some(Some(7)), "provisional stand-in must not downgrade full PGO O3");
            assert_eq!(written, 0, "no cache overwrite should occur over an existing full PGO O3 entry");
        }
        "verify_full" => {
            assert_eq!(x.call("go_into", [0, 0, 0])[1], 1);
            let ran = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).has_run_entry(heavy) });
            assert!(ran, "full PGO O3 entry survived intact");
            unsafe { ahead_o3_drain(up) };
            let f = &x.u.fns[heavy as usize];
            assert!(
                f.spec.as_ref().is_some_and(|s| s.deferred.as_ref().is_some_and(|d| d.tier1.is_some())),
                "entry still links as full PGO O3"
            );
            assert_eq!(x.call("go_into", [500, 0, 0])[1], standin_cache_want(500, 0));
        }
        other => panic!("unexpected phase {other}"),
    }
    std::mem::forget(x.u);
}

#[test]
fn ahead_o3_cached_standin_invalidates_on_callee_edit() {
    let Some((phase, dir)) = run_standin_cache_phases(
        "jit::ahead_o3_tests::ahead_o3_cached_standin_invalidates_on_callee_edit",
        "RELAX_STANDIN_INVALIDATE_PHASE",
        "RELAX_STANDIN_INVALIDATE_DIR",
        &["cold", "warm_edited"],
    ) else { return };

    let src = if phase == "warm_edited" {
        STANDIN_CACHE_SRC.replace("x.rotate_left(7) ^ 0x9e37", "(x.rotate_left(7) ^ 0x9e37).wrapping_add(5)")
    } else {
        STANDIN_CACHE_SRC.to_string()
    };
    let mut x = StandinCacheFixture::open(&dir, &src);
    let up = x.up();
    assert_eq!(x.call("go_into", [0, 0, 0])[1], 1);
    let heavy = x.slot("heavy");

    if phase == "cold" {
        unsafe { ahead_o3_drain(up) };
        assert!(unsafe { ahead_o3_standin(up, heavy) }.is_some());
        assert!(crate::owner::call(crate::owner::Class::Program, || unsafe { test_write_cache(up) }) > 0);
    } else {
        // `inner` changed on disk: `heavy`'s cached stand-in certificate must reject the stale entry,
        // recompile a fresh stand-in with the edited `inner`, and produce the edited result.
        unsafe { ahead_o3_drain(up) };
        let stats = ahead_o3_stats();
        assert!(stats[AO_COMPILED] >= 1, "edited inlined callee must invalidate stand-in and recompile: {stats:?}");
        assert!(unsafe { ahead_o3_standin(up, heavy) }.is_some(), "fresh stand-in built for edited callee");
        assert_eq!(x.call("go_into", [500, 0, 0])[1], standin_cache_want(500, 5), "first call runs updated code");
    }
    std::mem::forget(x.u);
}

#[test]
fn ahead_o3_cached_only_prevents_inlined_hop_creep_and_promotes_direct_callers() {
    isolated_test!(ahead_o3_cached_only_prevents_inlined_hop_creep_and_promotes_direct_callers);
    let path = std::env::temp_dir().join(format!("relax-ahead-cached-only-{}.rs", std::process::id()));
    std::fs::write(&path, r#"
pub fn cold_slow_path(x: i64) -> i64 { x.wrapping_mul(17) + 3 }
pub fn other_fn(x: i64) -> i64 { x + 1 }
"#).unwrap();
    let mut session = crate::Session::default();
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let mut prog = crate::program::Program::new(&session);
    prog.load_crate("ahead_cached_only", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let _ = std::fs::remove_file(&path);
    let find = |name: &str| {
        (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == name).unwrap()
    };
    let d_slow = find("cold_slow_path");
    let d_other = find("other_fn");
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, 0);
    let up = &mut *u as *mut Unit;

    let (slow, other) = crate::owner::call(crate::owner::Class::Program, || {
        (u.fn_id(FnKey::Inst(d_slow, Vec::new())), u.fn_id(FnKey::Inst(d_other, Vec::new())))
    });

    // Offering an uncached slot as cached_only (from a cached O2/O3 caller's relocs) must Skip.
    crate::owner::call(crate::owner::Class::Program, || unsafe {
        with_ahead_o3(up, |a| (&*up).ahead_o3_offer(a, slow, 0, true));
        assert_eq!(ahead_o3_pop(up), Some((slow, 0)));
        assert_eq!(ahead_o3_step(up, slow, 0), AheadStep::Skip, "uncached cached_only slot must skip compilation");

        // If a non-optimised / freshly-lowered caller later offers the same slot normally,
        // `ahead_o3_offer` promotes it out of `cached_only` and queues it for real compilation.
        with_ahead_o3(up, |a| (&*up).ahead_o3_offer(a, slow, 0, false));
        assert_eq!(ahead_o3_pop(up), Some((slow, 0)));
        assert_eq!(ahead_o3_step(up, slow, 0), AheadStep::Compile, "promoted slot must compile normally");

        // Verify `ahead_o3_inlined_cached` stays false on a cold boot and distinguishes cached
        // O2/O3 (and RIR_TIER_UP upgrades of linked slots) on a warm boot.
        let cdir = std::env::temp_dir().join(format!("relax-ahead-cached-only-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cdir);
        std::fs::create_dir_all(&cdir).unwrap();
        std::env::set_var("RELAX_CACHE_DIR", &cdir);
        test_open_cache(up);
        assert!(!(&*up).ahead_o3_inlined_cached(other));
        (&mut *up).fns[other as usize].compiled = true;
        (&*up).fns[other as usize].cached_o2.store(true, Ordering::Relaxed);
        assert!(!(&*up).ahead_o3_inlined_cached(other), "cold boot (warm_code_boot=false) never skips");
        (&mut *up).cache.as_mut().unwrap().warm_code_boot = true;
        assert!((&*up).ahead_o3_inlined_cached(other), "warm boot cached O2 without rir_refs is inlined-cached");
        (&*up).fns[other as usize].cached_o2.store(false, Ordering::Relaxed);
        assert!(!(&*up).ahead_o3_inlined_cached(other), "warm boot compiled O1/baseline is not inlined-cached");
        let _ = std::fs::remove_dir_all(&cdir);
    });
    drop(u);
}
