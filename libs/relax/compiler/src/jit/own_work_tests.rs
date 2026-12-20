use super::*;

/// floats.rs at O3 (diff_fast, 2026-11-03): the owner's constant drain, between two requests,
/// built a const fn (hex_float::parse_hex_exact, for an hf64! constant); a wait in that build
/// served a type check's constant (a Job) whose initializer calls the same fn. owner::nested
/// counted requests only, so the Job was not nested: its build of the fn was a "recursive
/// build", and its constant failed for good (no value, cbrt_round never compiled). Served
/// inside a wait of the owner's own work it is nested: cancelled (its requester asks again),
/// and nothing is marked failed.
#[test]
fn a_job_served_inside_the_drains_build_of_its_fn_is_cancelled_not_failed() {
    isolated_test!(a_job_served_inside_the_drains_build_of_its_fn_is_cancelled_not_failed);
    static OPEN: AtomicBool = AtomicBool::new(false);
    static JOB_DONE: AtomicBool = AtomicBool::new(false);
    static WORK_DONE: AtomicBool = AtomicBool::new(false);
    static WORK_NESTED: AtomicBool = AtomicBool::new(true);
    crate::borrowck::lazy::disable_gandalf();
    let source = "#![no_std]\nconst fn triple(x: u32) -> u32 { x * 3 }\nconst B: u32 = triple(2);\n";
    let path = std::env::temp_dir().join(format!("relax-own-work-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let mut session = crate::Session::default();
    // the initializer runs as JIT code, which compiles `triple` at its call
    session.options.ctfe = crate::options::Ctfe::Off;
    let session = std::sync::Arc::new(session);
    let mut prog = Program::new(&session);
    prog.load_crate("own_work", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    let def = |n: &str| prog.defs.iter().enumerate().find_map(|(i, _)| (prog.name(DefId(i as u32)) == n).then_some(DefId(i as u32))).unwrap();
    let (b, triple) = (def("B"), def("triple"));
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    // (the slot the initializer's code calls: `triple`'s constant-evaluation twin, ctfe_twin.rs)
    let f = u.fn_id(FnKey::Inst(triple, Vec::new()));
    let f = crate::ctfe_twin::twin(&u, f);
    let up = &mut *u as *mut Unit as usize;
    // the drain's build of `triple`, open while it waits (as a front's query latch makes it)
    *crate::owner::OWN_WORK_TEST.lock().unwrap() = Some(Box::new(move || unsafe {
        WORK_NESTED.store(crate::owner::nested(), Ordering::SeqCst);
        begin_build(up as *mut Unit, f).unwrap();
        OPEN.store(true, Ordering::SeqCst);
        crate::owner::pump_wait(&|| JOB_DONE.load(Ordering::SeqCst));
        end_build(up as *mut Unit, f);
        WORK_DONE.store(true, Ordering::SeqCst);
    }));
    // a type check's constant, asked for while the drain's build is open
    let job = std::thread::spawn(move || {
        while !OPEN.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        let r = std::panic::catch_unwind(|| crate::owner::call(crate::owner::Class::Job, || unsafe { (&mut *(up as *mut Unit)).const_addr(b, Vec::new()) }));
        JOB_DONE.store(true, Ordering::SeqCst);
        match r {
            Ok(a) => Err(format!("the nested constant was not cancelled: {:?}", a)),
            Err(p) if crate::preempt::is_preempted(&*p) => Ok(()),
            Err(p) => Err(format!("the nested constant panicked: {:?}", p.downcast_ref::<String>())),
        }
    });
    // a request: the owner's own work runs after it
    crate::owner::call(crate::owner::Class::Program, || {});
    job.join().unwrap().unwrap();
    while !WORK_DONE.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    assert!(!WORK_NESTED.load(Ordering::SeqCst), "the owner's own work is not nested");
    assert!(!u.const_failed.contains(&(b, Vec::new())), "the cancelled constant was marked failed");
    assert!(u.fns[f as usize].meta().build_err.is_none(), "{:?}", u.fns[f as usize].meta().build_err);
    // asked again, it evaluates
    let a = crate::owner::call(crate::owner::Class::Job, || unsafe { (&mut *(up as *mut Unit)).const_addr(b, Vec::new()) }).expect("B has a value");
    assert_eq!(unsafe { *(a as *const u32) }, 6);
    // (the isolated process owns the runtime globals)
    std::mem::forget(u);
    let _ = std::fs::remove_file(&path);
}
