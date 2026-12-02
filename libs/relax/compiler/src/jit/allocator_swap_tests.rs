use super::*;

/// the tests below pause the process's compile jobs: one at a time
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The swap waits for a running compile job however long it runs, and a job that starts during
/// the swap waits for its end, however long that takes: no time lets either go on (a job that
/// outlived the old 5 s cap, on a slow machine or in a big O3 build, had to be finished when the
/// swap went on). Shown by the order of events: the job ends only once the swap has looked at it
/// and not gone on, and the late job is seen held at the gate before the swap ends.
#[test]
fn the_swap_waits_for_a_running_job_and_holds_a_new_one_to_its_end() {
    isolated_test!(the_swap_waits_for_a_running_job_and_holds_a_new_one_to_its_end);
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    *PAUSE_LOOKS.0.lock().unwrap_or_else(|e| e.into_inner()) = 0;
    let job_over = std::sync::Arc::new(AtomicBool::new(false));
    let swapped = std::sync::Arc::new(AtomicBool::new(false));
    let (running_tx, running_rx) = std::sync::mpsc::channel();
    let (end_tx, end_rx) = std::sync::mpsc::channel::<()>();
    let flag = job_over.clone();
    let job = std::thread::spawn(move || {
        let guard = compile_job();
        running_tx.send(()).unwrap();
        end_rx.recv().unwrap();
        flag.store(true, Ordering::SeqCst);
        drop(guard);
    });
    running_rx.recv().unwrap();
    // the job ends once the swap has looked twice with it running (or once the swap went on)
    let went_on = swapped.clone();
    let ender = std::thread::spawn(move || {
        let (looks, wake) = &PAUSE_LOOKS;
        drop(wake.wait_while(looks.lock().unwrap_or_else(|e| e.into_inner()), |n| *n < 2 && !went_on.load(Ordering::SeqCst)).unwrap_or_else(|e| e.into_inner()));
        let early = went_on.load(Ordering::SeqCst);
        end_tx.send(()).unwrap();
        early
    });
    allocator_swap(0);
    {
        let _looks = PAUSE_LOOKS.0.lock().unwrap_or_else(|e| e.into_inner());
        swapped.store(true, Ordering::SeqCst);
        PAUSE_LOOKS.1.notify_all();
    }
    assert!(!ender.join().unwrap(), "the swap went on before the job it looked at ended");
    assert!(job_over.load(Ordering::SeqCst), "the swap went on with a compile job still running");
    job.join().unwrap();
    // a job that starts during the swap is held at the gate until the swap ends
    let started = std::sync::Arc::new(AtomicBool::new(false));
    let s2 = started.clone();
    let (id_tx, id_rx) = std::sync::mpsc::channel();
    let late = std::thread::spawn(move || {
        id_tx.send(crate::waits::me()).unwrap();
        let _guard = compile_job();
        s2.store(true, Ordering::SeqCst);
    });
    let late_id = id_rx.recv().unwrap();
    while !crate::waits::of(late_id).is_some_and(|w| w.label == "job gate") {
        assert!(!started.load(Ordering::SeqCst), "a job started inside the swap");
        std::thread::yield_now();
    }
    assert!(!started.load(Ordering::SeqCst), "a job started inside the swap");
    allocator_swap(1);
    late.join().unwrap();
    assert!(started.load(Ordering::SeqCst));
}

/// Two pauses take turns: a unit retired (or a program's fork) while an allocator swap is in
/// progress waits for that swap's end, and the swap's resume does not open the gate under it.
#[test]
fn pauses_take_turns() {
    isolated_test!(pauses_take_turns);
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let wait_for = |f: &AtomicBool| {
        let t0 = std::time::Instant::now();
        while !f.load(Ordering::SeqCst) {
            assert!(t0.elapsed().as_secs() < 30, "never happened");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    allocator_swap(0);
    let b_paused = std::sync::Arc::new(AtomicBool::new(false));
    let b_go = std::sync::Arc::new(AtomicBool::new(false));
    let (bp, bg) = (b_paused.clone(), b_go.clone());
    let b = std::thread::spawn(move || {
        pause_compile_jobs("second pause", false);
        bp.store(true, Ordering::SeqCst);
        while !bg.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        resume_compile_jobs(false);
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!b_paused.load(Ordering::SeqCst), "a second pause began inside the first");
    allocator_swap(1);
    wait_for(&b_paused);
    let c_started = std::sync::Arc::new(AtomicBool::new(false));
    let cs = c_started.clone();
    let c = std::thread::spawn(move || {
        let _job = compile_job();
        cs.store(true, Ordering::SeqCst);
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!c_started.load(Ordering::SeqCst), "a job started inside the second pause");
    b_go.store(true, Ordering::SeqCst);
    b.join().unwrap();
    c.join().unwrap();
    assert!(c_started.load(Ordering::SeqCst));
}

/// A request another thread queued with the owner during a pause is served when the pause
/// ends: the end wakes the owner (it slept with the request queued, and nothing else came).
#[test]
fn a_request_queued_during_a_pause_is_served_after_it() {
    isolated_test!(a_request_queued_during_a_pause_is_served_after_it);
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    owner::start();
    allocator_swap(0);
    let served = std::sync::Arc::new(AtomicBool::new(false));
    let s2 = served.clone();
    let other = std::thread::spawn(move || {
        owner::call(owner::Class::Program, || ());
        s2.store(true, Ordering::SeqCst);
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!served.load(Ordering::SeqCst), "the owner served another thread inside the pause");
    allocator_swap(1);
    let t0 = std::time::Instant::now();
    while !served.load(Ordering::SeqCst) {
        assert!(t0.elapsed().as_secs() < 30, "the request queued during the pause was never served");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    other.join().unwrap();
}

/// The fork the loader hands programs (`fork` through loader_symbol / dlsym) still parks the
/// compile jobs: it returns only after a running job ended, and the child (which may compile
/// lazily) starts with no job counted elsewhere.
#[cfg(unix)]
#[test]
fn the_programs_fork_waits_for_running_jobs() {
    isolated_test!(the_programs_fork_waits_for_running_jobs);
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    owner::start();
    let addr = loader_symbol(b"fork").expect("the loader provides fork");
    assert_eq!(addr, relax_fork as *const () as usize);
    let fork: extern "C" fn() -> i32 = unsafe { std::mem::transmute(addr) };
    let job_over = std::sync::Arc::new(AtomicBool::new(false));
    let (running_tx, running_rx) = std::sync::mpsc::channel();
    let flag = job_over.clone();
    let job = std::thread::spawn(move || {
        let guard = compile_job();
        running_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(800));
        flag.store(true, Ordering::SeqCst);
        drop(guard);
    });
    running_rx.recv().unwrap();
    let pid = fork();
    if pid == 0 {
        if owner::busy_for_other(os::thread::current()) {
            os::thread::exit_now(2);
        }
        if BG_ACTIVE.load(Ordering::SeqCst) != 0 || BG_PAUSE.load(Ordering::SeqCst) {
            os::thread::exit_now(1);
        }
        let grandchild = fork();
        if grandchild == 0 {
            os::thread::exit_now(0);
        }
        let mut status = 0;
        let ok = grandchild > 0 && unsafe { waitpid(grandchild, &mut status, 0) } == grandchild && status == 0;
        os::thread::exit_now(if ok { 0 } else { 3 });
    }
    assert!(pid > 0, "fork failed");
    assert!(job_over.load(Ordering::SeqCst), "the program's fork went ahead with a compile job running");
    extern "C" {
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    }
    let mut status = 0i32;
    assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
    assert_eq!(status, 0, "child exit {} (1 = jobs counted or paused, 2 = parent's owner role held, 3 = second fork or grandchild failed)", status >> 8);
    job.join().unwrap();
}

/// A pause never waits for a job that waits on the owner, however deep in jobs its thread is:
/// such a thread is not running compile work, and its request is one the pause holds back (it
/// was counted at depth 2 and the pause waited for it for good: a devhub test gate's spawn,
/// 2026-11-04). Its request is served once the pause ends.
#[test]
fn a_pause_does_not_wait_for_a_nested_job_waiting_on_the_owner() {
    isolated_test!(a_pause_does_not_wait_for_a_nested_job_waiting_on_the_owner);
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    owner::start();
    let wait_for = |f: &AtomicBool, what: &str| {
        let t0 = std::time::Instant::now();
        while !f.load(Ordering::SeqCst) {
            assert!(t0.elapsed().as_secs() < 30, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    let (in_job, served) = (std::sync::Arc::new(AtomicBool::new(false)), std::sync::Arc::new(AtomicBool::new(false)));
    let (j, s) = (in_job.clone(), served.clone());
    let nested = std::thread::spawn(move || {
        let _outer = compile_job();
        let _inner = compile_job();
        j.store(true, Ordering::SeqCst);
        while paused_for() == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        owner::call(owner::Class::Program, || ());
        s.store(true, Ordering::SeqCst);
    });
    wait_for(&in_job, "the nested job never began");
    let (paused, go) = (std::sync::Arc::new(AtomicBool::new(false)), std::sync::Arc::new(AtomicBool::new(false)));
    let (p, g) = (paused.clone(), go.clone());
    let pauser = std::thread::spawn(move || {
        allocator_swap(0);
        p.store(true, Ordering::SeqCst);
        while !g.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        allocator_swap(1);
    });
    wait_for(&paused, "the pause waited for a job that waits on the owner");
    assert!(!served.load(Ordering::SeqCst), "the owner served another thread inside the pause");
    go.store(true, Ordering::SeqCst);
    pauser.join().unwrap();
    wait_for(&served, "the nested job's request was never served after the pause");
    nested.join().unwrap();
}

/// A spawn's fork (Relax std's Command with pre_exec closures: `__relax_fork_exec`) goes ahead
/// while a compile job runs: its child runs only code built before the fork and never compiles,
/// so nothing waits for the job (the loader's plain `fork` does, above).
#[cfg(unix)]
#[test]
fn a_spawns_fork_does_not_wait_for_running_jobs() {
    isolated_test!(a_spawns_fork_does_not_wait_for_running_jobs);
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let addr = loader_symbol(b"__relax_fork_exec").expect("the loader provides __relax_fork_exec");
    let fork_exec: extern "C" fn() -> i32 = unsafe { std::mem::transmute(addr) };
    let (job_over, go) = (std::sync::Arc::new(AtomicBool::new(false)), std::sync::Arc::new(AtomicBool::new(false)));
    let (running_tx, running_rx) = std::sync::mpsc::channel();
    let (flag, g) = (job_over.clone(), go.clone());
    let job = std::thread::spawn(move || {
        let guard = compile_job();
        running_tx.send(()).unwrap();
        while !g.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        flag.store(true, Ordering::SeqCst);
        drop(guard);
    });
    running_rx.recv().unwrap();
    let pid = fork_exec();
    if pid == 0 {
        os::thread::exit_now(if crate::forkexec::exec_child() { 0 } else { 1 });
    }
    assert!(pid > 0, "fork failed");
    assert!(!job_over.load(Ordering::SeqCst), "the spawn's fork waited for a running compile job");
    go.store(true, Ordering::SeqCst);
    extern "C" {
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    }
    let mut status = 0i32;
    assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
    assert_eq!(status, 0, "the child was not marked as a spawn's child");
    assert_eq!(crate::forkexec::relax_fork_exec_done(pid), 0);
    job.join().unwrap();
}
