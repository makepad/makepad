use super::*;

/// A live session's landing checks (program requests) waited 374-583 ms behind an app thread's
/// lazy compile whose front, on the owner, waited for back ends other threads ran (2026-11-04).
/// The front gives the owner back: a program request asked meanwhile is served while that build
/// is still in flight, and the front is asked again once the build ended.
#[test]
fn a_program_request_is_not_held_behind_a_front_waiting_for_a_build() {
    isolated_test!(a_program_request_is_not_held_behind_a_front_waiting_for_a_build);
    crate::borrowck::lazy::disable_gandalf();
    let source = "#![no_std]\npub fn triple(x: u32) -> u32 { x * 3 }\n";
    let path = std::env::temp_dir().join(format!("relax-front-yield-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let session = std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(&session);
    prog.load_crate("front_yield", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let triple = prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == "triple").then_some(DefId(i as u32))).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let f = u.fn_id(FnKey::Inst(triple, Vec::new()));
    let up = &mut *u as *mut Unit as usize;
    // Enter lazy_compile's owner front first (before the other builder's flight begins),
    // then start the flight on the owner so the front waits on the owner and yields it to
    // the program request rather than parking before the owner in ClaimGuard::acquire.
    CODE_CACHE_EMPTY.store(true, Ordering::SeqCst);
    let builder = me();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let before = LAZY_FRONT_REQUESTS.load(Ordering::Acquire);
    crate::owner::post_queued(crate::owner::Class::Program, move || unsafe {
        let _ = entered_tx.send(());
        let _ = release_rx.recv();
        begin_flight(up as *mut Unit, f, builder, &[f]);
        let _ = done_tx.send(());
    });
    entered_rx.recv().unwrap();
    // an app thread calls it: its front queues behind the barrier, then sees the flight on the owner
    let app = std::thread::spawn(move || rt_compile_in(up, f as u64));
    while LAZY_FRONT_REQUESTS.load(Ordering::Acquire) == before {
        std::thread::yield_now();
    }
    let _ = release_tx.send(());
    done_rx.recv().unwrap();
    let owner = crate::owner::owner_tid();
    while !crate::waits::of(owner).is_some_and(|w| w.kind == crate::waits::Kind::Build) {
        std::thread::yield_now();
    }
    // a program request meanwhile (a landing check): served while the build is in flight
    let served = std::sync::Arc::new(AtomicBool::new(false));
    let s = served.clone();
    let check = std::thread::spawn(move || crate::owner::call(crate::owner::Class::Program, || unsafe {
        s.store(true, Ordering::SeqCst);
        (&*(up as *mut Unit)).fns[f as usize].is_inflight(Ordering::Acquire)
    }));
    let t0 = std::time::Instant::now();
    while !served.load(Ordering::SeqCst) {
        assert!(t0.elapsed().as_secs() < 30, "the program request waited behind the front's wait for the build");
        std::thread::yield_now();
    }
    assert!(check.join().unwrap(), "served before the build ended");
    // off the owner it waits for that build, by name and with who runs it
    let wait = loop {
        match crate::waits::snapshot().into_iter().find(|w| w.kind == crate::waits::Kind::Build && w.thread != owner) {
            Some(w) => break w,
            None => std::thread::yield_now(),
        }
    };
    assert_eq!((wait.object, wait.holder, wait.label), (f as u64, builder, "front_yield::triple"), "the wait names the build");
    // the build ends (its finish): the front is asked again and builds `triple` itself
    crate::owner::publish(|| unsafe { end_flight(up as *mut Unit, &[f]) });
    assert_ne!(app.join().unwrap(), 0);
    assert!(u.fns[f as usize].meta().build_err.is_none(), "{:?}", u.fns[f as usize].meta().build_err);
    // (the isolated process owns the runtime globals)
    std::mem::forget(u);
    let _ = std::fs::remove_file(&path);
}

/// `fns` of a fresh unit made of `source`, and the path of the source.
fn unit_of(name: &str, source: &str, fns: &[&str]) -> (Box<Unit>, Vec<u32>, std::path::PathBuf) {
    crate::borrowck::lazy::disable_gandalf();
    let path = std::env::temp_dir().join(format!("relax-{name}-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let session = std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(&session);
    prog.load_crate(name, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let def = |n: &str| prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == n).then_some(DefId(i as u32))).unwrap();
    let defs: Vec<DefId> = fns.iter().map(|n| def(n)).collect();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let ids = defs.into_iter().map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect();
    SPEC_UNIT.store(&mut *u as *mut Unit, Ordering::Release);
    (u, ids, path)
}

/// `n` fns (`f0`, `f1`, ..) in a fresh unit, and the path of their source.
fn fn_unit(name: &str, n: usize) -> (Box<Unit>, Vec<u32>, std::path::PathBuf) {
    let names: Vec<String> = (0..n).map(|i| format!("f{i}")).collect();
    let source: String = std::iter::once("#![no_std]\n".to_string()).chain(names.iter().enumerate().map(|(i, f)| format!("pub fn {f}(x: u32) -> u32 {{ x * {} }}\n", i + 2))).collect();
    unit_of(name, &source, &names.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Blocks until `n` back ends stopped at BACK_END_GATE 3. A speculative build of `up` that ended
/// without its back end (spec_dropped) fails the test with its reason.
fn back_ends_held(up: usize, n: u32) {
    let mut seen = BACK_END_STOPPED.0.lock().unwrap_or_else(|e| e.into_inner());
    while BACK_ENDS_HELD.load(Ordering::SeqCst) < n {
        if let Some((_, slot, why)) = seen.iter().find(|d| d.0 == up) {
            panic!("the speculative build of #{slot} will not come to its gate: {why}");
        }
        seen = BACK_END_STOPPED.1.wait(seen).unwrap_or_else(|e| e.into_inner());
    }
}

/// The app's pool on every token, giving none up (it neither lends nor reaches a checkpoint),
/// and more builds queued than the JIT runs at once, one of them waited for by a program thread
/// through the owner: every build runs, the caller gets its code, and no JIT thread holds or
/// waits for a token. The 11-05 deadlock (the slicer's workers on every token, each waiting for
/// a build that needed one) with its cause gone, not held shut.
#[test]
fn compile_jobs_run_while_every_app_token_is_held() {
    isolated_test!(compile_jobs_run_while_every_app_token_is_held, cores = 8);
    use makepad_cpu_budget as budget;
    use std::sync::Arc;
    // (past the startup's widths: the JIT runs as wide as its own pool)
    HEADLESS.store(true, Ordering::Release);
    let (u, fns, path) = fn_unit("every_token_held", budget::background_limit() as usize + 2);
    let up = &*u as *const Unit as usize;
    let waits = crate::waits::jit_token_waits();
    // On a thread that runs no new code and does not sleep while it holds them: under the JIT a
    // thread waiting for a compile of its own or sleeping lends its tokens.
    let (full, done) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let holder = {
        let (full, done) = (full.clone(), done.clone());
        std::thread::spawn(move || {
            full.store(done.load(Ordering::SeqCst), Ordering::SeqCst);
            std::thread::yield_now();
            let permits: Vec<u32> = (0..budget::limit()).map(|_| budget::admit(budget::VISIBLE, budget::APP, "a busy pool job")).collect();
            full.store(true, Ordering::SeqCst);
            while !done.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            for permit in permits {
                budget::release(permit);
            }
        })
    };
    while !full.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    for &f in &fns[1..] {
        queue::spec(up, f);
    }
    let waited = fns[0];
    let caller = std::thread::spawn(move || rt_compile_in(up, waited as u64));
    // (a cycle through the budget reads as a chain in the wait registry: a plain failure)
    while !caller.is_finished() || queue::counts()[queue::SPEC] + queue::running()[queue::SPEC] != 0 {
        if let Some(chain) = crate::inspect::budget_deadlock(1_000_000_000) {
            panic!("deadlock: {chain}");
        }
        std::thread::yield_now();
    }
    assert_ne!(caller.join().unwrap(), 0, "the program thread waiting through the owner gets its code");
    for &f in &fns {
        assert!(u.fns[f as usize].meta().build_err.is_none(), "a build failed: {:?}", u.fns[f as usize].meta().build_err);
    }
    let held = budget::tokens();
    assert!(held.holders.iter().all(|h| h.client == budget::APP), "only the app holds tokens: {}", budget::report_string());
    assert!(held.waiting.iter().all(|w| w.client == budget::APP), "no JIT thread waits for one: {}", budget::report_string());
    assert_eq!(crate::waits::jit_token_waits(), waits, "the boundary counted no token wait on a JIT thread");
    done.store(true, Ordering::SeqCst);
    holder.join().unwrap();
    // (the isolated process owns the runtime globals)
    std::mem::forget(u);
    let _ = std::fs::remove_file(&path);
}

/// Every build the JIT's own width starts, held at its back end's start, and more queued behind
/// them: the app's pool admits Background work up to its limit at once, and its Visible job is
/// never asked to yield. The app is never starved for the JIT.
#[test]
fn app_jobs_are_admitted_while_every_drain_builds() {
    isolated_test!(app_jobs_are_admitted_while_every_drain_builds, cores = 8);
    use makepad_cpu_budget as budget;
    HEADLESS.store(true, Ordering::Release);
    let b = budget::background_limit() as usize;
    let (u, fns, path) = fn_unit("every_drain_builds", b + 2);
    let up = &*u as *const Unit as usize;
    BACK_END_GATE.store(3, Ordering::SeqCst);
    for &f in &fns {
        queue::spec(up, f);
    }
    back_ends_held(up, b as u32);
    assert_eq!((queue::running()[queue::SPEC], queue::counts()[queue::SPEC]), (b, 2), "the JIT runs its own width and queues the rest: {}", queue::pool_line());
    // (Background counts all that runs against its ceiling, so it goes first; Visible's is higher)
    let background: Vec<u32> = (0..budget::background_limit()).map(|i| {
        budget::Admission::default().poll(budget::BACKGROUND, budget::APP, "the app's Background work")
            .unwrap_or_else(|| panic!("Background job {i} of the app is let in at once: {}", budget::report_string()))
    }).collect();
    let visible = budget::Admission::default().poll(budget::VISIBLE, budget::APP, "the app's Visible job")
        .unwrap_or_else(|| panic!("the app's Visible job is let in at once: {}", budget::report_string()));
    assert!(!budget::should_yield(visible), "the app's Visible job is not asked to yield to the JIT: {}", budget::report_string());
    for permit in background {
        budget::release(permit);
    }
    budget::release(visible);
    BACK_END_GATE.store(0, Ordering::SeqCst);
    while queue::counts()[queue::SPEC] + queue::running()[queue::SPEC] != 0 {
        std::thread::yield_now();
    }
    for &f in &fns {
        assert!(u.fns[f as usize].meta().build_err.is_none(), "a build failed: {:?}", u.fns[f as usize].meta().build_err);
    }
    std::mem::forget(u);
    let _ = std::fs::remove_file(&path);
}
