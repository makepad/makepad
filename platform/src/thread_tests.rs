    use super::*;
    use std::sync::mpsc;
    static POOL_TESTS: Mutex<()> = Mutex::new(());

    /// Each test pool has room for its concurrent jobs even on a small lease.
    const POOL_TEST_CORES: usize = 8;
    /// Set in the child whose process budget is sized for the two tests below.
    const POOL_CHILD: &str = "MAKEPAD_POOL_TESTS_CHILD";
    /// Cx uses the process pool, and Relax's thread-wide lend acts on the process budget.
    /// Only these tests need the child. All other test pools own their budgets.
    const IN_OWN_BUDGET: &[&str] = &[
        "a_cx_that_ends_leaves_the_process_pool_to_the_others",
        "a_fan_out_caller_takes_its_own_token_back_instead_of_a_new_admission",
    ];

    /// A failed child test may leave threads holding process permits. Stop there so another
    /// test cannot wait for them indefinitely.
    static POOL_TEST_FAILED: AtomicBool = AtomicBool::new(false);
    struct MarksAFailure;
    impl Drop for MarksAFailure {
        fn drop(&mut self) {
            if std::thread::panicking() {
                POOL_TEST_FAILED.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Runs a process-budget test only in the child and checks the runner lists it.
    macro_rules! in_own_budget {
        ($name:ident) => {
            if std::env::var_os(POOL_CHILD).is_none() {
                assert!(IN_OWN_BUDGET.contains(&stringify!($name)), "{} runs in the pool tests' process: list it in IN_OWN_BUDGET", stringify!($name));
                return;
            }
            if POOL_TEST_FAILED.load(Ordering::SeqCst) {
                println!("{}: not run, a pool test before it failed", stringify!($name));
                return;
            }
            let _marks_a_failure = MarksAFailure;
        };
    }

    /// Runs both process-budget tests serially with [`POOL_TEST_CORES`] set before first use.
    /// Reports the child's first failure or any listed test it missed.
    #[test]
    fn the_pool_tests_run_in_a_budget_of_their_own() {
        if std::env::var_os(POOL_CHILD).is_some() {
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--test-threads=1"])
            .args(IN_OWN_BUDGET.iter().map(|name| format!("thread::tests::{name}")))
            .env(POOL_CHILD, "1")
            .env("MAKEPAD_CPU_CORES", POOL_TEST_CORES.to_string())
            .output()
            .unwrap();
        let all = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let with = |verdict: &str| -> Vec<&str> {
            IN_OWN_BUDGET.iter().copied().filter(|name| all.contains(&format!("test thread::tests::{name} ... {verdict}"))).collect()
        };
        if let Some(failed) = with("FAILED").first() {
            // its panic: libtest's line for its thread and the message under it, else the JIT's report
            let lines: Vec<&str> = all.lines().collect();
            let mark = format!("thread 'thread::tests::{failed}' ");
            let panic = lines
                .windows(2)
                .find(|w| w[0].starts_with(&mark) && w[0].contains(" panicked at "))
                .map(|w| format!("{} ({})", w[1].trim(), w[0].trim()))
                .or_else(|| lines.iter().find(|l| l.contains("\"kind\":\"panic\"")).map(|l| l.trim().to_string()))
                .unwrap_or_else(|| "no panic line".to_string());
            panic!("{failed} failed in the pool tests' process: {panic}\n{all}");
        }
        let passed = with("ok");
        assert!(
            passed.len() == IN_OWN_BUDGET.len() && output.status.success(),
            "the pool tests' process ({}) passed {} of the {} listed; not run: {:?}\n{all}",
            output.status,
            passed.len(),
            IN_OWN_BUDGET.len(),
            IN_OWN_BUDGET.iter().filter(|name| !passed.contains(name)).collect::<Vec<_>>()
        );
    }

    fn worker_join<T: Send + 'static>(handle: TaskHandle<T>) -> Result<T, TaskError> {
        std::thread::spawn(move || handle.join()).join().unwrap()
    }

    /// Polls state the test cannot wait on otherwise, such as the pool's own. Stays awake:
    /// under the JIT a thread asleep (on a lock, a channel, the clock, a build) lends its
    /// process-budget tokens.
    fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let began = std::time::Instant::now();
        while !ready() {
            assert!(began.elapsed() < NOTHING_MOVES, "timed out waiting for {what}");
            std::thread::yield_now();
        }
    }

    /// State a test and its jobs wait on together, each for the other's next step: none of them
    /// watches the clock. A broken rule shows in the state itself, with every worker held and a job
    /// still queued, and the test asserts on that. The bound only ends a wait that nothing can end.
    struct Together<T> {
        state: Mutex<T>,
        wake: Condvar,
    }
    /// No step of these tests comes near it, on any load: a step is a handoff between threads.
    const NOTHING_MOVES: Duration = Duration::from_secs(300);
    impl<T> Together<T> {
        fn new(state: T) -> Arc<Self> {
            Arc::new(Together { state: Mutex::new(state), wake: Condvar::new() })
        }
        fn change<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
            let r = f(&mut self.state.lock().unwrap_or_else(|p| p.into_inner()));
            self.wake.notify_all();
            r
        }
        fn until(&self, what: &str, mut done: impl FnMut(&T) -> bool) -> std::sync::MutexGuard<'_, T> {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let (state, waited) = self.wake.wait_timeout_while(state, NOTHING_MOVES, |s| !done(s)).unwrap_or_else(|p| p.into_inner());
            assert!(!waited.timed_out(), "nothing moved in {NOTHING_MOVES:?} waiting for {what}");
            state
        }
    }
    /// Ends the jobs a test holds when it ends, by its failing too.
    struct AtEnd<F: FnMut()>(F);
    impl<F: FnMut()> Drop for AtEnd<F> {
        fn drop(&mut self) {
            (self.0)()
        }
    }

    /// CPU tokens a test keeps out of the budget, on a thread of their own that stays awake (see
    /// `wait_for`): a test's own thread sleeps all the time. Dropped, it gives back what it still
    /// holds, so a test that failed leaves the budget as it found it.
    struct HeldTokens {
        shared: Arc<(AtomicUsize, AtomicBool)>,
        holder: Option<std::thread::JoinHandle<()>>,
    }

    impl HeldTokens {
        fn new(budget: &BudgetHandle, count: usize, label: &'static str) -> Self {
            fn hold(budget: &BudgetHandle, permits: &mut Vec<u32>, keep: &AtomicUsize) -> bool {
                while permits.len() > keep.load(Ordering::Relaxed) {
                    budget.release(permits.pop().unwrap());
                }
                std::thread::yield_now();
                !permits.is_empty()
            }
            let shared = Arc::new((AtomicUsize::new(count), AtomicBool::new(false)));
            let theirs = shared.clone();
            let budget = budget.clone();
            let holder = std::thread::spawn(move || {
                let (keep, held) = &*theirs;
                let mut permits = Vec::new();
                // Warm this loop before taking tokens: waiting for a build can lend this thread's tokens.
                hold(&budget, &mut permits, keep);
                permits.extend((0..count).map(|_| {
                    budget.admit(makepad_cpu_budget::INTERACTIVE, makepad_cpu_budget::APP, label)
                }));
                held.store(true, Ordering::Release);
                while hold(&budget, &mut permits, keep) {}
            });
            wait_for("the test's tokens to be held", || shared.1.load(Ordering::Acquire));
            Self { shared, holder: Some(holder) }
        }
        fn give_back_one(&self) {
            self.shared.0.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl Drop for HeldTokens {
        fn drop(&mut self) {
            self.shared.0.store(0, Ordering::Relaxed);
            let _ = self.holder.take().unwrap().join();
        }
    }

    fn test_pool(workers: usize) -> TaskPool {
        test_pool_on(workers, BudgetHandle::of_cores(POOL_TEST_CORES as u32))
    }

    fn test_pool_on(workers: usize, budget: BudgetHandle) -> TaskPool {
        TaskPool::create(ThreadSpawner::for_current_thread(workers + 1), workers, budget).unwrap()
    }

    impl TaskPool {
        /// The existing reserve fixture has no spares.
        fn create_with(spawner: ThreadSpawner, general: usize, reserve: usize, budget: BudgetHandle) -> Result<Self, SpawnError> {
            PoolInner::create_with(spawner, general, 0, 0, reserve, budget)
        }
    }

    /// The calling thread's QoS class and relative priority as one rank, higher runs first.
    #[cfg(target_vendor = "apple")]
    fn thread_rank() -> i32 {
        unsafe extern "C" {
            fn pthread_self() -> *mut std::ffi::c_void;
            fn pthread_get_qos_class_np(thread: *mut std::ffi::c_void, class: *mut u32, relative: *mut i32) -> i32;
        }
        let (mut class, mut relative) = (0, 0);
        assert_eq!(unsafe { pthread_get_qos_class_np(pthread_self(), &mut class, &mut relative) }, 0, "the thread's QoS reads back");
        class as i32 * 100 + relative
    }

    /// The pool is made by the UI thread once it runs at UserInteractive (`warm_task_pool`), and a
    /// new thread takes its creator's QoS. Its workers still run below it, at the class of the job
    /// they hold, so a frame wins the cores it shares with jobs.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn pool_workers_run_below_the_ui_thread() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(Cx::set_thread_priority(CxThreadPriority::UserInteractive), PriorityStatus::Applied, "the UI thread's priority applies");
        let ui = thread_rank();
        let pool = PoolInner::create_with(ThreadSpawner::for_current_thread(3), 1, 0, 0, 1, BudgetHandle::of_cores(POOL_TEST_CORES as u32)).unwrap();
        // The general worker parks with a Background job, so the Interactive job goes to the reserve.
        let (open, parked) = parked_background(&pool, thread_rank);
        let reserve = worker_join(pool.submit(Class::Interactive, thread_rank).unwrap()).unwrap();
        drop(open);
        let general = worker_join(parked).unwrap();
        assert!(general < ui && reserve < ui, "every worker runs below the UI thread: ranks {general} (general, Background job) and {reserve} (Interactive reserve) against the UI's {ui}");
    }

    fn test_pool_with_spares(general: usize, spares: usize) -> TaskPool {
        let budget = BudgetHandle::of_cores(8);
        PoolInner::create_with(ThreadSpawner::for_current_thread(general + spares + 1), general, spares, 0, 0, budget).unwrap()
    }

    /// Returns once the job is inside without_permit. Dropping the sender opens its gate,
    /// including if an assertion on the test thread unwinds.
    fn parked_background<T: Send + 'static>(
        pool: &TaskPool,
        resumed: impl FnOnce() -> T + Send + 'static,
    ) -> (mpsc::Sender<()>, TaskHandle<T>) {
        let (inside, entered) = mpsc::channel();
        let (open, gate) = mpsc::channel();
        let job = pool.submit(Class::Background, move || {
            without_permit(|| {
                inside.send(()).unwrap();
                let _ = gate.recv();
            });
            resumed()
        }).unwrap();
        entered.recv_timeout(NOTHING_MOVES).expect("the Background job must reach its gate inside without_permit");
        (open, job)
    }

    /// A job that yields between its steps lets a job of its class queued behind it run first,
    /// though their class has one permit (a four-core budget): the budget's FIFO alone keeps that
    /// permit with the older job until it ends.
    #[test]
    fn a_job_yielding_between_steps_lets_a_queued_class_mate_run_first() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = PoolInner::create_with(ThreadSpawner::for_current_thread(3), 2, 0, 0, 0, BudgetHandle::of_cores(4)).unwrap();
        assert_eq!(pool.budget().background_limit(), 1, "the budget has one Background permit");
        let order = Arc::new(Mutex::new(Vec::new()));
        let (started, running) = mpsc::channel();
        let (go_on, queued) = mpsc::channel::<()>();
        let long = pool.submit(Class::Background, {
            let order = order.clone();
            move || {
                order.lock().unwrap().push("long job, first step");
                started.send(()).unwrap();
                queued.recv_timeout(NOTHING_MOVES).expect("the class mate queues");
                yield_to_waiting();
                order.lock().unwrap().push("long job, second step");
            }
        }).unwrap();
        running.recv_timeout(NOTHING_MOVES).expect("the long job starts");
        let mate = pool.submit(Class::Background, {
            let order = order.clone();
            move || order.lock().unwrap().push("class mate")
        }).unwrap();
        wait_for("the class mate to wait for the Background permit", || {
            pool.budget().tokens().waiting.iter().any(|w| w.class == makepad_cpu_budget::BACKGROUND)
        });
        go_on.send(()).unwrap();
        worker_join(long).unwrap();
        worker_join(mate).unwrap();
        assert_eq!(*order.lock().unwrap(), ["long job, first step", "class mate", "long job, second step"],
            "the queued class mate runs between the long job's steps");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_visible_job_runs_while_every_general_workers_job_waits_without_its_permit() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool_with_spares(2, 2);
        let (open_a, a) = parked_background(&pool, || ());
        let (open_b, b) = parked_background(&pool, || ());
        assert_eq!(pool.inner.state.lock().unwrap().parked, 2, "both Background jobs must be parked before Visible queues");
        let visible = pool.submit(Class::Visible, || ()).unwrap();
        wait_for("Visible to finish with both Background gates closed", || visible.is_finished());
        worker_join(visible).expect("Visible must complete on a spare");
        assert_eq!(pool.inner.state.lock().unwrap().parked, 2, "Visible must complete while both jobs still wait");
        drop((open_a, open_b));
        worker_join(a).unwrap();
        worker_join(b).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_job_waiting_for_a_token_at_a_checkpoint_frees_its_worker() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool_with_spares(2, 2);
        let budget = pool.budget();
        let gate = Together::new((0, false));
        let open = || gate.change(|(_, go)| *go = true);
        let _end = AtEnd(open);
        let jobs = [(); 2].map(|_| {
            let gate = gate.clone();
            pool.submit(Class::Background, move || {
                gate.change(|(started, _)| *started += 1);
                drop(gate.until("permission to checkpoint", |(_, go)| *go));
                checkpoint().expect("the Background job must resume with a token");
            }).unwrap()
        });
        drop(gate.until("both Background jobs to hold their tokens", |(started, _)| *started == 2));
        let held = HeldTokens::new(budget, 6, "six Interactive tokens");
        let mut requests = [budget.admission(), budget.admission()];
        let poll = |request: &mut makepad_cpu_budget::Admission| {
            request.poll(makepad_cpu_budget::INTERACTIVE, makepad_cpu_budget::APP, "checkpoint pressure")
        };
        for request in &mut requests {
            assert!(poll(request).is_none(), "each Interactive request must wait while all eight tokens are held");
        }
        // Keep work queued at both checkpoints. This job also needs a Background token,
        // so it stays queued when a spare starts its admission.
        let queued_background = pool.submit(Class::Background, || ()).unwrap();
        open();
        wait_for("both Background jobs to park in budget admission at their checkpoints", || {
            let tokens = budget.tokens();
            pool.inner.state.lock().unwrap().parked == 2
                && tokens.running == 6
                && tokens.waiting.iter().filter(|w| w.class == makepad_cpu_budget::BACKGROUND).count() >= 2
        });
        let permits = requests.map(|mut request| {
            let permit = poll(&mut request).expect("a yielded token must admit each Interactive waiter in order");
            AtEnd(move || budget.release(permit))
        });
        let visible = pool.submit(Class::Visible, || ()).unwrap();
        drop(permits);
        // Six tokens stay held. Visible can start below seven, Background only below five.
        wait_for("Visible to finish while the Background budget is full", || visible.is_finished());
        worker_join(visible).expect("Visible must complete on a spare");
        assert_eq!(pool.inner.state.lock().unwrap().parked, 2, "both checkpoint jobs must stay parked through Visible completion");
        drop(held);
        for job in jobs {
            worker_join(job).unwrap();
        }
        worker_join(queued_background).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_job_that_waits_for_a_token_with_nothing_queued_frees_its_worker() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool_with_spares(2, 2);
        let budget = pool.budget();
        let gate = Together::new((0, false));
        let open = || gate.change(|(_, go)| *go = true);
        let _end = AtEnd(open);
        let jobs = [(); 2].map(|_| {
            let gate = gate.clone();
            pool.submit_named(Class::Background, "model", move || {
                gate.change(|(started, _)| *started += 1);
                drop(gate.until("permission to checkpoint", |(_, go)| *go));
                checkpoint().expect("the Background job must regain its token");
            }).unwrap()
        });
        drop(gate.until("both Background jobs to hold their tokens", |(started, _)| *started == 2));
        let held = HeldTokens::new(budget, 6, "six Interactive tokens");
        let mut outside = budget.admission();
        let mut poll = || outside.poll(makepad_cpu_budget::INTERACTIVE, makepad_cpu_budget::APP, "outside the pool");
        assert!(poll().is_none(), "the external request must wait for a checkpoint to release a token");
        open();
        wait_for("both workers to park with an empty pool queue", || {
            let waiting = budget.tokens().waiting.iter().filter(|w| w.class == makepad_cpu_budget::BACKGROUND).count();
            let state = pool.inner.state.lock().unwrap();
            waiting == 2 && state.parked == 2 && state.queues.iter().all(VecDeque::is_empty)
        });
        let visible = pool.submit_named(Class::Visible, "draw", || ()).unwrap();
        budget.release(poll().expect("the external request must receive a yielded token"));
        // Six tokens stay held: Visible has room and neither Background job can resume.
        wait_for("late Visible work to complete on a spare", || visible.is_finished());
        worker_join(visible).expect("Visible must finish while the checkpoint jobs wait");
        assert_eq!(pool.inner.state.lock().unwrap().parked, 2, "neither Background job may resume before Visible completes");
        assert!(pool.summary().lines().any(|line| line == "starts: model=2 draw=1"),
            "the summary must count each popped label and list the most starts first");
        drop(held);
        for job in jobs {
            worker_join(job).expect("each parked Background job must resume");
        }
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_parked_job_resumes_at_once_and_holds_back_new_starts() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool_with_spares(1, 2);
        let (resumed, at_resume) = mpsc::channel();
        let (finish_a, end_a) = mpsc::channel::<()>();
        let a_ending = Arc::new(AtomicBool::new(false));
        let (g1, a) = parked_background(&pool, {
            let inner = pool.inner.clone();
            let ending = a_ending.clone();
            move || {
                let snapshot = {
                    let state = inner.state.lock().unwrap();
                    (state.active, state.queues[2].len())
                };
                resumed.send(snapshot).unwrap();
                let _ = end_a.recv();
                ending.store(true, Ordering::Release);
            }
        });
        let (started, b_started) = mpsc::channel();
        let (g2, end_b) = mpsc::channel();
        let b = pool.submit(Class::Background, gate_job(started, end_b)).unwrap();
        b_started.recv_timeout(NOTHING_MOVES).expect("B must take A's place");
        let c = pool.submit(Class::Background, move || a_ending.load(Ordering::Acquire)).unwrap();
        drop(g1);
        assert_eq!(at_resume.recv_timeout(NOTHING_MOVES), Ok((2, 1)), "A must resume alongside B with C still queued");
        drop(g2);
        worker_join(b).unwrap();
        wait_for("both spare threads to go idle after B ends", || {
            pool.inner.workers.iter().filter(|w| w.idle.load(Ordering::SeqCst)).count() == 2
        });
        {
            let state = pool.inner.state.lock().unwrap();
            assert_eq!((state.active, state.queues[2].len()), (1, 1), "A alone must hold back C at the general limit");
        }
        drop(finish_a);
        worker_join(a).unwrap();
        wait_for("C to finish when A gives back the last place", || c.is_finished());
        assert!(worker_join(c).unwrap(), "C must start after A is allowed to end");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_stretch_of_no_spare_waits_is_reported_once_as_it_begins_and_once_after_it() {
        let (mut spare, mut reports) = (NoSpare::default(), Vec::new());
        let at = |t: f64| move || t;
        spare.begin(at(10.0), [0, 2, 5], 2, &mut reports);
        assert_eq!(reports, vec![SpareReport::Began { queued: [0, 2, 5], parked: 2 }], "the stretch's first wait, with its queues");
        spare.begin(at(10.1), [0, 3, 5], 2, &mut reports);
        assert_eq!(reports.len(), 1, "a wait already running is not a new one");
        spare.end_episode(at(10.25));
        // hundreds of short waits in a busy second: one stretch, nothing per wait
        for k in 0..300 {
            let t = 10.3 + k as f64 * 0.002;
            spare.begin(at(t), [0, 1, 1], 2, &mut reports);
            spare.end_episode(at(t + 0.001));
            spare.end_stretch_if_quiet(at(t + 0.001), false, &mut reports);
        }
        assert_eq!(reports.len(), 1, "waits less than {NO_SPARE_QUIET_S} s apart add no lines");
        let last = 10.3 + 299.0 * 0.002 + 0.001;
        spare.end_stretch_if_quiet(at(last + NO_SPARE_QUIET_S * 0.5), false, &mut reports);
        assert_eq!(reports.len(), 1, "not yet quiet for long enough");
        spare.end_stretch_if_quiet(at(last + NO_SPARE_QUIET_S), false, &mut reports);
        let Some(SpareReport::Ended { lasted, episodes, longest }) = reports.pop() else { panic!("the stretch's end: {reports:?}") };
        assert_eq!(episodes, 301, "every wait counted");
        assert!((longest - 0.25).abs() < 1e-9, "the longest wait: {longest}");
        assert!((lasted - (last - 10.0)).abs() < 1e-9, "from the first wait to the last one's end: {lasted}");
        assert_eq!(reports.len(), 1, "the stretch made two lines in all: its start and its end");
        reports.clear();
        spare.begin(at(20.0), [0, 1, 0], 1, &mut reports);
        assert!(matches!(reports.pop(), Some(SpareReport::Began { .. })), "a later stretch is reported again");
        spare.end_stretch_if_quiet(at(20.5), true, &mut reports);
        assert!(reports.is_empty(), "a running wait is no stretch's end");
        spare.end_episode(at(20.5));
        spare.end_stretch_if_quiet(at(20.5), true, &mut reports);
        assert_eq!(reports, vec![SpareReport::Ended { lasted: 0.5, episodes: 1, longest: 0.5 }], "a pool that closes reports its open stretch");
    }

    #[test]
    fn with_no_spare_free_queued_work_waits_for_a_job_to_end() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool_with_spares(1, 1);
        let (open_a, a) = parked_background(&pool, || std::thread::current().id());
        let (open_b, b) = parked_background(&pool, || ());
        let c = pool.submit(Class::Visible, || std::thread::current().id()).unwrap();
        {
            let state = pool.inner.state.lock().unwrap();
            assert_eq!(state.parked, 2, "both physical workers must still be parked");
            assert_eq!((state.active, state.queues[1].len()), (0, 1), "C must stay queued with room in the count and no free thread");
        }
        drop(open_a);
        let first_worker = worker_join(a).unwrap();
        wait_for("C to finish while B is still parked", || c.is_finished());
        assert_eq!(worker_join(c).unwrap(), first_worker, "C must run on A's released worker");
        drop(open_b);
        worker_join(b).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_visible_job_runs_on_the_visible_reserve_when_every_thread_is_parked() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = PoolInner::create_with(ThreadSpawner::for_current_thread(8), 1, 1, 1, 0, BudgetHandle::of_cores(8)).unwrap();
        wait_for("all three workers to go idle before the first submit", || {
            pool.inner.workers.iter().all(|w| w.idle.load(Ordering::SeqCst))
        });
        let (open_a, a) = parked_background(&pool, || ());
        let (open_b, b) = parked_background(&pool, || ());
        let reserve = &pool.inner.workers[pool.inner.all_class];
        assert_eq!(pool.inner.state.lock().unwrap().parked, 2, "both all-class workers must have parked before Visible queues");
        let visible = pool.submit(Class::Visible, || std::thread::current().id()).unwrap();
        wait_for("Visible to finish with both gates closed", || visible.is_finished());
        assert_eq!(worker_join(visible).unwrap(), reserve.thread.get().unwrap().id(), "Visible must run on its reserve");
        assert_eq!(pool.inner.state.lock().unwrap().parked, 2, "both Background jobs must still be parked after Visible completes");
        drop((open_a, open_b));
        worker_join(a).unwrap();
        worker_join(b).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn at_one_worker_a_visible_job_preempts_a_background_job_at_its_checkpoint() {
        assert_visible_preempts_background(checkpoint);
    }

    #[test]
    fn a_job_polling_checkpoint_when_due_gives_its_token_to_a_waiting_higher_class() {
        assert_visible_preempts_background(checkpoint_when_due);
    }

    fn assert_visible_preempts_background(poll: fn() -> Result<(), Stale>) {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let budget = BudgetHandle::of_cores(2);
        let pool = PoolInner::create_with(ThreadSpawner::for_current_thread(2), 1, 1,
            visible_reserve(&budget), interactive_reserve(&budget), budget).unwrap();
        let gate = Arc::new(AtomicBool::new(false));
        let _end = AtEnd(|| gate.store(true, Ordering::Release));
        let (started, running) = mpsc::channel();
        let go = gate.clone();
        let budget = pool.budget().clone();
        let background = pool.submit(Class::Background, move || {
            started.send(()).unwrap();
            loop {
                poll().expect("Background must keep or regain its token");
                if go.load(Ordering::Acquire) {
                    break;
                }
                std::thread::yield_now();
            }
            assert!(budget.tokens().holders.iter().any(|h| h.class == makepad_cpu_budget::BACKGROUND && !h.lent),
                "Background must hold its token again after Visible finishes");
        }).unwrap();
        running.recv_timeout(NOTHING_MOVES).expect("Background must hold the only lower-class token");
        wait_for("the other workers to be idle before Visible queues", || {
            pool.inner.workers.iter().filter(|w| w.idle.load(Ordering::SeqCst)).count() == 3
        });
        let inner = pool.inner.clone();
        let visible = pool.submit(Class::Visible, move || {
            // The budget releases Background's token before its worker marks itself parked.
            // Hold the Visible token until both halves of the yield are observable.
            wait_for("Background to park at its checkpoint", || inner.state.lock().unwrap().parked == 1);
            let waiting = inner.budget.tokens().waiting.iter().any(|w| w.class == makepad_cpu_budget::BACKGROUND);
            let active = inner.state.lock().unwrap().active;
            (std::thread::current().id(), waiting, active)
        }).unwrap();
        wait_for("Visible to complete while the Background gate is closed", || visible.is_finished());
        let (worker, waiting, active) = worker_join(visible).expect("Visible must finish before Background is released");
        assert_eq!(worker, pool.inner.workers[pool.inner.all_class].thread.get().unwrap().id(), "Visible must start on its reserve");
        assert!(waiting, "the checkpoint must retain Background's ticket while Visible holds the token");
        assert_eq!(active, 0, "neither the parked job nor the Visible reserve may use a general place");
        assert!(!background.is_finished(), "Background must stay in its loop through Visible completion");
        gate.store(true, Ordering::Release);
        worker_join(background).expect("Background must return from its checkpoint and finish after its gate opens");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// A Background job computes a `ComputeOnce` value and paces at its checkpoints; a Visible job
    /// that preempted it asks for the same value. The waiting job frees the token, so the
    /// computation goes on and both finish (with `OnceLock`, the waiter blocks holding the only
    /// token while the computation stays parked for it). No pool job's wait counts as the UI
    /// thread's; a UI thread's contended wait does, once.
    #[test]
    fn a_job_waiting_on_a_compute_once_value_frees_its_token_for_the_job_computing_it() {
        use makepad_core_util::once::ComputeOnce;
        #[derive(Debug, PartialEq)]
        struct Basis(u32);
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let budget = BudgetHandle::of_cores(2);
        let pool = PoolInner::create_with(ThreadSpawner::for_current_thread(2), 1, 1,
            visible_reserve(&budget), interactive_reserve(&budget), budget).unwrap();
        let ui_waits = UI_THREAD_WAITS.load(Ordering::SeqCst);
        let cell = Arc::new(ComputeOnce::<Basis>::new());
        let asked = Arc::new(AtomicBool::new(false));
        let _end = AtEnd(|| asked.store(true, Ordering::Release));
        let (started, building) = mpsc::channel();
        let background = pool.submit(Class::Background, {
            let (cell, asked) = (cell.clone(), asked.clone());
            move || cell.get_or_init(|| {
                started.send(()).unwrap();
                // Paces until the Visible job asked; it can only ask once this job gave way.
                while !asked.load(Ordering::Acquire) {
                    checkpoint_when_due().expect("Background must keep or regain its token");
                    std::thread::yield_now();
                }
                checkpoint_when_due().expect("Background must regain its token from the waiting job");
                Basis(5)
            }).0
        }).unwrap();
        building.recv_timeout(NOTHING_MOVES).expect("Background must start computing the value");
        wait_for("the other workers to be idle before Visible queues", || {
            pool.inner.workers.iter().filter(|w| w.idle.load(Ordering::SeqCst)).count() == 3
        });
        let visible = pool.submit(Class::Visible, {
            let (cell, asked) = (cell.clone(), asked.clone());
            move || {
                asked.store(true, Ordering::Release);
                cell.get_or_init(|| Basis(0)).0
            }
        }).unwrap();
        assert_eq!(worker_join(visible).expect("the waiting job must finish"), 5, "the waiting job reads the computed value");
        assert_eq!(worker_join(background).expect("the computing job must finish"), 5, "the computing job returns its value");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
        assert_eq!(UI_THREAD_WAITS.load(Ordering::SeqCst), ui_waits, "a pool job's wait is not the UI thread's");

        // A UI thread asks while a thread computes: it waits (no crash), counted.
        #[derive(Debug, PartialEq)]
        struct OnUi(u32);
        let cell = Arc::new(ComputeOnce::<OnUi>::new());
        let (started, building) = mpsc::channel();
        let computing = std::thread::spawn({
            let cell = cell.clone();
            move || cell.get_or_init(|| {
                started.send(()).unwrap();
                wait_for("the UI thread to wait for the value", || UI_THREAD_WAITS.load(Ordering::SeqCst) > ui_waits);
                OnUi(3)
            }).0
        });
        building.recv_timeout(NOTHING_MOVES).expect("the thread must start computing the value");
        let read = std::thread::spawn(move || {
            makepad_core_util::ui_thread::mark_ui_thread();
            cell.get_or_init(|| OnUi(0)).0
        }).join().unwrap();
        assert_eq!((read, computing.join().unwrap()), (3, 3), "the UI thread waits for the computed value");
        assert_eq!(UI_THREAD_WAITS.load(Ordering::SeqCst), ui_waits + 1, "the UI thread's wait is counted");
    }

    fn process_test_budget() -> BudgetHandle {
        assert!(std::env::var_os(POOL_CHILD).is_some(), "a process-budget test must run in the pool tests' child");
        BudgetHandle::process()
    }

    /// A job that reports it started and then waits for a release.
    fn gate_job(
        started: mpsc::Sender<()>,
        release: mpsc::Receiver<u32>,
    ) -> impl FnOnce() -> u32 + Send + 'static {
        move || {
            started.send(()).unwrap();
            release.recv().unwrap_or(0)
        }
    }

    #[test]
    fn worker_completion_is_taken_once_and_ui_join_is_refused() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let spawner = ThreadSpawner::for_current_thread(2);
        let mut handle = spawner
            .spawn_worker(ThreadOptions::default(), || 42)
            .unwrap();
        while !handle.is_finished() {
            std::thread::yield_now();
        }
        assert_eq!(handle.try_take().unwrap().unwrap(), 42);
        assert!(handle.try_take().is_none());

        let handle = spawner
            .spawn_worker(ThreadOptions::default(), || 7)
            .unwrap();
        assert_eq!(handle.join(), Err(TaskError::WouldBlockUi));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn task_poll_retries_instead_of_waiting_for_the_result_mutex() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let state = Arc::new(TaskState::default());
        let mut handle = TaskHandle {
            state: state.clone(),
            token: CancellationToken::new(),
            class: None,
            ui_thread: std::thread::current().id(),
            priority_status: priority_state(PriorityStatus::Applied),
            native_join: None,
        };
        let mut slot = state.result.lock().unwrap();
        *slot = Some(Ok(42));
        state.finished.store(true, Ordering::Release);

        assert!(handle.try_take().is_none());
        drop(slot);
        assert_eq!(handle.try_take().unwrap().unwrap(), 42);
    }

    #[test]
    fn worker_name_stack_and_panic_are_reported() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let spawner = ThreadSpawner::for_current_thread(2);
        let named = spawner
            .spawn_worker(
                ThreadOptions {
                    name: Some("runtime-test-name".into()),
                    stack_size: Some(MIN_THREAD_STACK_SIZE),
                    ..Default::default()
                },
                || std::thread::current().name().map(str::to_owned),
            )
            .unwrap();
        assert_eq!(
            worker_join(named).unwrap().as_deref(),
            Some("runtime-test-name")
        );
        assert!(matches!(
            spawner.spawn_worker(
                ThreadOptions {
                    stack_size: Some(MIN_THREAD_STACK_SIZE - 1),
                    ..Default::default()
                },
                || (),
            ),
            Err(SpawnError::InvalidStackSize { requested })
                if requested == MIN_THREAD_STACK_SIZE - 1
        ));
        let prioritized = spawner
            .spawn_worker(
                ThreadOptions {
                    priority: CxThreadPriority::Utility,
                    ..Default::default()
                },
                || (),
            )
            .unwrap();
        wait_for("priority application", || {
            prioritized.priority_status() != PriorityStatus::Pending
        });
        assert_eq!(prioritized.priority_status(), PriorityStatus::Applied);
        worker_join(prioritized).unwrap();
        let panicked = spawner
            .spawn_worker(ThreadOptions::default(), || panic!("completion panic"))
            .unwrap();
        assert!(matches!(worker_join(panicked), Err(TaskError::Panicked(_))));
    }

    #[test]
    fn cancellation_wakes_waiter() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let spawner = ThreadSpawner::for_current_thread(2);
        let token = CancellationToken::new();
        let waiter_token = token.clone();
        let handle = spawner
            .spawn_worker(ThreadOptions::default(), move || {
                waiter_token.wait_until(Cx::monotonic_now() + NOTHING_MOVES.as_secs_f64())
            })
            .unwrap();
        token.cancel();
        assert_eq!(worker_join(handle).unwrap(), WaitOutcome::Cancelled);
    }

    #[test]
    fn closed_runtime_refuses_new_work() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let spawner = ThreadSpawner::for_current_thread(2);
        spawner.close_runtime();
        assert!(matches!(
            spawner.spawn_worker(ThreadOptions::default(), || ()),
            Err(SpawnError::RuntimeClosed)
        ));
        assert!(matches!(
            spawner.scheduler(),
            Err(SpawnError::RuntimeClosed)
        ));
        assert!(matches!(
            TaskPool::create(spawner, 1, BudgetHandle::of_cores(POOL_TEST_CORES as u32)),
            Err(SpawnError::RuntimeClosed)
        ));
    }

    #[test]
    fn cancellation_registration_race_wakes_every_waiter_and_reuses_nodes() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let token = CancellationToken::new();
        let waiters: Vec<_> = (0..8)
            .map(|_| {
                let token = token.clone();
                std::thread::spawn(move || {
                    // Multiple waits on one thread reuse one registry node.
                    let _ = token.wait_until(Cx::monotonic_now() - 1.0);
                    token.wait_until(Cx::monotonic_now() + NOTHING_MOVES.as_secs_f64())
                })
            })
            .collect();
        // Some registrations may still be in flight.
        token.cancel();
        for waiter in waiters {
            assert_eq!(waiter.join().unwrap(), WaitOutcome::Cancelled);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn task_poll_does_not_join_a_published_but_live_thread() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let state = Arc::new(TaskState::default());
        let worker_state = state.clone();
        let (release_tx, release_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            worker_state.complete(Ok(42));
            release_rx.recv().unwrap();
        });
        let mut handle = TaskHandle {
            state,
            token: CancellationToken::new(),
            class: None,
            ui_thread: std::thread::current().id(),
            priority_status: priority_state(PriorityStatus::Applied),
            native_join: Some(thread),
        };
        wait_for("payload publication", || handle.is_finished());
        // This must return before the thread is allowed to exit.
        assert_eq!(handle.try_take(), Some(Ok(42)));
        release_tx.send(()).unwrap();
    }

    #[test]
    fn deferred_frame_jobs_share_one_step_per_frame() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.use_closed_task_pool();
        cx.use_inline_frame_jobs();
        let pool = cx.task_pool();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let frame_thread = std::thread::current().id();
        let mut stepped = pool.submit_stepped_frame_job(Class::Visible, move || {
            let started_on = std::thread::current().id();
            assert_eq!(started_on, frame_thread, "the frame thread creates the step");
            std::future::poll_fn(move |_| {
                assert_eq!(std::thread::current().id(), started_on, "every inline step runs where it started");
                let n = counted.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 3 { Poll::Ready(n) } else { Poll::Pending }
            })
        }).unwrap();
        let value = String::from("one shot");
        let mut once = pool.submit_frame_job(Class::Visible, move || value).unwrap();

        frame_jobs_new_frame();
        assert_eq!(stepped.try_take(), None, "the first step yields");
        assert!(!stepped.is_finished(), "polling again in this frame must leave the job pending");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "two polls in one frame run exactly one step");
        assert_eq!(once.try_take(), None, "the stepped job took the one-shot job's turn");

        frame_jobs_new_frame();
        assert_eq!(once.try_take(), Some(Ok(String::from("one shot"))), "the one-shot job gets the next turn");
        assert!(!stepped.is_finished(), "the one-shot job took this frame's turn");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "the stepped job waits for a free turn");

        frame_jobs_new_frame();
        assert!(!stepped.is_finished(), "the second step yields");
        assert_eq!(calls.load(Ordering::Relaxed), 2, "is_finished runs exactly one step on a free turn");
        frame_jobs_new_frame();
        assert!(stepped.is_finished(), "the third step completes");
        assert_eq!(stepped.try_take(), Some(Ok(3)), "a ready value can be taken in the same frame");
        assert_eq!(stepped.try_take(), None, "a ready value is delivered only once");

        let total = Arc::new(AtomicUsize::new(0));
        let job = |finish_at: Option<usize>| {
            let polls = total.clone();
            pool.submit_stepped_frame_job(Class::Visible, move || {
                let mut steps = 0;
                std::future::poll_fn(move |_| {
                    polls.fetch_add(1, Ordering::Relaxed);
                    steps += 1;
                    if Some(steps) == finish_at { Poll::Ready(steps) } else { Poll::Pending }
                })
            }).unwrap()
        };
        let mut endless = job(None);
        let mut five = job(Some(5));
        let mut result = None;
        for frame in 1..=10 {
            frame_jobs_new_frame();
            assert!(!endless.is_finished(), "the first job stays pending");
            assert_eq!(endless.try_take(), None, "repeat polls of the winner cannot reserve its next turn");
            result = five.try_take();
            assert_eq!(total.load(Ordering::Relaxed), frame, "exactly one poll runs in frame {frame}");
            if result.is_some() { break; }
        }
        assert_eq!(result, Some(Ok(5)), "the second job gets five turns within ten frames");
    }

    #[test]
    fn deferred_frame_jobs_release_the_step_on_cancel_drop_or_panic() {
        // The counter's captured Arc also probes when the driver drops the closure.
        let calls = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let pending = || {
            let counted = calls.clone();
            let started = starts.clone();
            FrameJob::later(move || {
                started.fetch_add(1, Ordering::Relaxed);
                std::future::poll_fn(move |_| {
                    counted.fetch_add(1, Ordering::Relaxed);
                    Poll::<()>::Pending
                })
            })
        };
        drop(pending());
        assert_eq!(starts.load(Ordering::Relaxed), 0, "dropping before the first frame never starts the job");
        assert_eq!(Arc::strong_count(&calls), 1, "dropping the unstarted job releases the start closure");
        frame_jobs_new_frame();
        let mut cancelled = pending();
        assert_eq!(starts.load(Ordering::Relaxed), 0, "submitting a deferred job leaves start for its frame");
        assert_eq!(cancelled.try_take(), None, "the job yields before cancellation");
        assert_eq!(starts.load(Ordering::Relaxed), 1, "the first due frame creates and runs the step");
        cancelled.token().cancel();
        assert_eq!(cancelled.try_take(), Some(Err(TaskError::Cancelled)), "cancellation needs no frame turn");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "a cancelled job never takes another step");
        assert_eq!(Arc::strong_count(&calls), 1, "cancellation releases the closure while the handle lives");

        frame_jobs_new_frame();
        let mut discarded = pending();
        assert!(!discarded.is_finished(), "the job yields before drop");
        drop(discarded);
        assert_eq!(calls.load(Ordering::Relaxed), 2, "dropping a pending job calls no further step");
        assert_eq!(Arc::strong_count(&calls), 1, "dropping the job releases its closure");

        frame_jobs_new_frame();
        let counted = calls.clone();
        let mut panicked = FrameJob::later(move || std::future::poll_fn(move |_| -> Poll<()> {
            counted.fetch_add(1, Ordering::Relaxed);
            panic!("frame step panicked");
        }));
        let report = PanicReport { message: "frame step panicked".into() };
        assert_eq!(panicked.try_take(), Some(Err(TaskError::Panicked(report))), "a step panic preserves its message");
        assert_eq!(Arc::strong_count(&calls), 1, "a panicked job releases its closure");
        assert_eq!(panicked.try_take(), None, "a panic is delivered only once");
        assert_eq!(calls.load(Ordering::Relaxed), 3, "later frames never poll the dropped future again");
    }

    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    #[test]
    fn worker_frame_jobs_step_until_ready_or_cancelled() {
        async fn add_after_yield(sum: &std::cell::Cell<u32>, amount: u32, owner: ThreadId) {
            let mut first = true;
            std::future::poll_fn(|_| {
                assert_eq!(std::thread::current().id(), owner, "the future is always polled on its start thread");
                if std::mem::take(&mut first) { Poll::Pending } else { Poll::Ready(()) }
            }).await;
            sum.set(sum.get() + amount);
        }

        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        let submitter = std::thread::current().id();
        let starts = Arc::new(AtomicUsize::new(0));
        let submit = |pool: &TaskPool, inline| {
            let starts = starts.clone();
            pool.submit_stepped_frame_job(Class::Visible, move || {
                starts.fetch_add(1, Ordering::Relaxed);
                let owner = std::thread::current().id();
                assert_eq!(owner == submitter, inline, "only the inline pool starts on the submitting frame thread");
                let sum = std::rc::Rc::new(std::cell::Cell::new(0));
                async move {
                    add_after_yield(&sum, 2, owner).await;
                    add_after_yield(&sum, 3, owner).await;
                    sum.get()
                }
            }).unwrap()
        };
        let mut ready = submit(&pool, false);
        let mut inline = submit(&pool.clone().with_inline_frame_jobs(), true);
        for _ in 0..2 {
            frame_jobs_new_frame();
            assert_eq!(inline.try_take(), None, "each await yields to a new frame");
        }
        frame_jobs_new_frame();
        let inline_result = inline.try_take();
        assert_eq!(inline_result, Some(Ok(5)), "the inline future retains its Rc across both awaits");

        let hold_poll = || {
            let polls = Arc::new(AtomicUsize::new(0));
            let counted = polls.clone();
            let (entered, started) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            let job = pool.submit_stepped_frame_job(Class::Visible, move || std::future::poll_fn(move |_| {
                if counted.fetch_add(1, Ordering::Relaxed) != 0 { return Poll::Ready(()); }
                entered.send(()).unwrap();
                wait.recv().unwrap();
                Poll::Pending
            })).unwrap();
            started.recv_timeout(NOTHING_MOVES).expect("the worker enters the poll before the owner stops it");
            (job, release, polls)
        };
        let (mut cancelled, release, cancel_polls) = hold_poll();
        cancelled.cancel();
        release.send(()).unwrap();
        let (discarded, release, drop_polls) = hold_poll();
        let (finished, detached) = mpsc::channel();
        drop(pool.submit_frame_job(Class::Visible, move || finished.send(()).unwrap()).unwrap());
        drop(discarded);
        release.send(()).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).expect("all worker jobs must finish");

        assert_eq!(ready.try_take(), inline_result, "the worker and inline futures give the same result");
        assert_eq!(starts.load(Ordering::Relaxed), 2, "each driver calls start exactly once");
        assert_eq!(cancelled.try_take(), Some(Err(TaskError::Cancelled)), "the worker reports cancellation after Pending");
        assert_eq!(cancel_polls.load(Ordering::Relaxed), 1, "no poll followed the one in flight at cancellation");
        assert_eq!(drop_polls.load(Ordering::Relaxed), 1, "no poll followed the one in flight at drop");
        assert_eq!(detached.try_recv(), Ok(()), "dropping a queued worker one-shot still detaches it");
    }

    #[test]
    fn pool_workers_are_warm_before_the_first_job() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(3);
        wait_for("workers to start", || {
            pool.inner.started.load(Ordering::Acquire) == 3
        });
        assert_eq!(pool.inner.started.load(Ordering::Acquire), 3);
        assert_eq!(pool.inner.completed.load(Ordering::Relaxed), 0);
        assert_eq!(pool.worker_count(), 3);

        let first = pool.submit(Class::Visible, || 5).unwrap();
        assert_eq!(worker_join(first).unwrap(), 5);
        assert_eq!(pool.inner.completed.load(Ordering::Relaxed), 1);

        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
        assert_eq!(pool.inner.exited.load(Ordering::Acquire), 3);
        assert!(!pool.is_open());
        assert!(matches!(
            pool.submit(Class::Visible, || ()),
            Err(SubmitError::Closed)
        ));
    }

    /// A Web Worker that fails to start drops its closure unrun; one that traps is reported lost
    /// (maybe after its closure dropped). Either is its worker's exit, counted once. Once no
    /// worker that takes every class is left, the open pool closes and cancels what it queued:
    /// callers see no width and a refusal and work inline, never waiting on a dead queue.
    #[test]
    fn a_pool_whose_workers_never_run_closes_and_cancels_its_queue() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let budget = BudgetHandle::of_cores(POOL_TEST_CORES as u32);
        // two general workers, a spare and an Interactive reserve
        let pool = PoolInner::unspawned(std::thread::current().id(), 2, 1, 0, 1, budget);
        let mut background = pool.submit(Class::Background, || 1).unwrap();
        let mut interactive = pool.submit(Class::Interactive, || 2).unwrap();
        drop(PoolWorkerExit(pool.inner.clone(), 0));
        pool.inner.worker_exited(1);
        pool.inner.worker_exited(1);
        assert_eq!(pool.inner.exited.load(Ordering::Acquire), 2, "a lost worker counts once");
        assert_eq!(pool.worker_count(), 2, "the spare still takes every class");
        assert!(background.try_take().is_none() && interactive.try_take().is_none());

        drop(PoolWorkerExit(pool.inner.clone(), 2));
        assert_eq!(pool.worker_count(), 0);
        assert!(matches!(background.try_take(), Some(Err(TaskError::Cancelled))));
        assert!(matches!(interactive.try_take(), Some(Err(TaskError::Cancelled))), "an Interactive reserve alone is no pool");
        assert!(matches!(pool.submit(Class::Interactive, || ()), Err(SubmitError::Closed)));
        let mut exited = pool.shutdown_handle();
        assert!(exited.try_take().is_none(), "the reserve has not exited");
        drop(PoolWorkerExit(pool.inner.clone(), 3));
        assert!(matches!(exited.try_take(), Some(Ok(()))));
        assert_eq!(pool.inner.exited.load(Ordering::Acquire), 4);
    }

    /// A worker lost on a job (a trapped Web Worker) never returns to answer it: the pool
    /// answers the job's handle, so no caller waits on it forever.
    #[test]
    fn the_job_of_a_lost_worker_is_answered() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        let (started_tx, started) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let mut job = pool.submit(Class::Background, move || {
            started_tx.send(()).unwrap();
            let _ = gate.recv();
            5
        }).unwrap();
        started.recv().unwrap();
        pool.inner.worker_exited(0);
        assert!(matches!(job.try_take(), Some(Err(TaskError::WorkerLost))));
        assert_eq!(pool.worker_count(), 0, "its one worker lost, the pool is closed");
        drop(release);
        worker_join(pool.shutdown_handle()).unwrap();
        assert_eq!(pool.inner.exited.load(Ordering::Acquire), 1, "the worker counts once");
    }

    #[test]
    fn pool_jobs_complete_in_order_of_availability() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let order = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocking_order = order.clone();
        let blocking = pool
            .submit(Class::Visible, {
                let gate = gate_job(started_tx, release_rx);
                move || {
                    let value = gate();
                    blocking_order.lock().unwrap().push("A");
                    value
                }
            })
            .unwrap();
        started_rx.recv_timeout(NOTHING_MOVES).unwrap();

        let mut handles = Vec::new();
        for tag in ["B", "C", "D"] {
            let order = order.clone();
            handles.push(
                pool.submit(Class::Visible, move || {
                    order.lock().unwrap().push(tag);
                })
                .unwrap(),
            );
        }
        for handle in handles {
            worker_join(handle).unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec!["B", "C", "D"]);

        release_tx.send(9).unwrap();
        assert_eq!(worker_join(blocking).unwrap(), 9);
        assert_eq!(*order.lock().unwrap(), vec!["B", "C", "D", "A"]);
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn pool_cancel_pending_shutdown_cancels_queued_and_joins() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let running = pool
            .submit(Class::Visible, gate_job(started_tx, release_rx))
            .unwrap();
        started_rx.recv_timeout(NOTHING_MOVES).unwrap();
        let queued_light = pool.submit(Class::Visible, || 1).unwrap();
        let queued_heavy = pool.submit(Class::Background, || 2).unwrap();

        let shutdown = pool.shutdown_pool(ShutdownMode::CancelPending);
        assert!(!pool.is_open());
        assert!(running.token().is_cancelled());
        release_tx.send(3).unwrap();
        assert_eq!(worker_join(running).unwrap(), 3);
        assert_eq!(worker_join(queued_light), Err(TaskError::Cancelled));
        assert_eq!(worker_join(queued_heavy), Err(TaskError::Cancelled));
        worker_join(shutdown).unwrap();
        assert_eq!(pool.inner.exited.load(Ordering::Acquire), 1);
        assert_eq!(pool.inner.state.lock().unwrap().queues[1].len(), 0);
        assert_eq!(pool.inner.state.lock().unwrap().queues[2].len(), 0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn stop_workers_closes_static_pools_and_cancels_dedicated_workers() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        static POOLS: OnceLock<(TaskPool, TaskPool)> = OnceLock::new();
        let spawner = ThreadSpawner::for_current_thread(4);
        let (idle, busy) = POOLS.get_or_init(|| {
            (
                TaskPool::create(spawner.clone(), 2, BudgetHandle::of_cores(POOL_TEST_CORES as u32)).unwrap(),
                TaskPool::create(spawner.clone(), 1, BudgetHandle::of_cores(POOL_TEST_CORES as u32)).unwrap(),
            )
        });
        wait_for("idle static workers", || {
            idle.inner.started.load(Ordering::Acquire) == 2
        });
        let (token_tx, token_rx) = mpsc::channel::<CancellationToken>();
        let (started_tx, started_rx) = mpsc::channel();
        let running = busy
            .submit(Class::Background, move || {
                let token = token_rx.recv().unwrap();
                started_tx.send(()).unwrap();
                while !token.is_cancelled() {
                    std::thread::park();
                }
                7
            })
            .unwrap();
        // Closing the pool cancels the token and unparks its running worker.
        let worker = running.token();
        token_tx.send(worker.clone()).unwrap();
        started_rx.recv().unwrap();
        let queued = busy
            .submit(Class::Background, || -> () {
                panic!("queued work ran after stop")
            })
            .unwrap();
        let (token_tx, token_rx) = mpsc::channel::<CancellationToken>();
        let (began_tx, began_rx) = mpsc::channel();
        let dedicated = spawner
            .spawn_worker(ThreadOptions::default(), move || {
                let token = token_rx.recv().unwrap();
                began_tx.send(()).unwrap();
                while !token.is_cancelled() {
                    std::thread::yield_now();
                }
            })
            .unwrap();
        token_tx.send(dedicated.token()).unwrap();
        // running when the runtime closes (a worker cancelled before it starts never runs)
        began_rx.recv().unwrap();

        crate::restart::stop_workers(&spawner);
        assert!(!idle.is_open() && !busy.is_open());
        assert!(worker.is_cancelled());
        assert_eq!(worker_join(queued), Err(TaskError::Cancelled));
        assert_eq!(worker_join(running), Ok(7));
        assert_eq!(worker_join(dedicated), Ok(()));
        worker_join(idle.shutdown_handle()).unwrap();
        worker_join(busy.shutdown_handle()).unwrap();
        assert_eq!(idle.inner.exited.load(Ordering::Acquire), 2);
        assert_eq!(busy.inner.exited.load(Ordering::Acquire), 1);
        assert_eq!(
            spawner
                .spawn_worker(ThreadOptions::default(), || ())
                .unwrap_err(),
            SpawnError::RuntimeClosed
        );
    }

    #[test]
    fn pool_reports_panic_and_keeps_worker_alive() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        let failed = pool
            .submit(Class::Visible, || panic!("pool task panic"))
            .unwrap();
        let Err(TaskError::Panicked(report)) = worker_join(failed) else {
            panic!("panicking job did not report TaskError::Panicked");
        };
        assert_eq!(&*report.message, "pool task panic");
        let next = pool.submit(Class::Visible, || 31).unwrap();
        assert_eq!(worker_join(next).unwrap(), 31);
        assert_eq!(pool.inner.state.lock().unwrap().queues[1].len(), 0);
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn task_queue_orders_replaces_and_prunes_without_locking() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        let mut queue: TaskQueue<u32> = TaskQueue::new(Class::Visible, 1, 16);
        let order = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<u32>();
        let first_order = order.clone();
        queue
            .push(&pool, 1, true, QueueOrder::Lifo, move || {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv();
                first_order.lock().unwrap().push(1);
            })
            .unwrap();
        started_rx.recv_timeout(NOTHING_MOVES).unwrap();
        assert_eq!(queue.in_flight(), 1);

        for key in [2, 3] {
            let order = order.clone();
            queue
                .push(&pool, key, true, QueueOrder::Lifo, move || {
                    order.lock().unwrap().push(key)
                })
                .unwrap();
        }
        assert_eq!(queue.staged_len(), 2);
        assert_eq!(queue.retain(|key| *key != 2), vec![2]);
        assert!(queue.contains(&3));
        let replaced_order = order.clone();
        queue
            .push(&pool, 3, true, QueueOrder::Lifo, move || {
                replaced_order.lock().unwrap().push(30)
            })
            .unwrap();
        assert_eq!(queue.staged_len(), 1, "replace keeps one job per key");

        release_tx.send(0).unwrap();
        wait_for("first job to finish", || queue.in_flight() == 0);
        queue.pump(&pool);
        wait_for("replacement to run", || {
            queue.is_idle() && order.lock().unwrap().len() == 2
        });
        assert_eq!(*order.lock().unwrap(), vec![1, 30]);
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn fan_out_helpers_observe_the_callers_stale_ticket() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(3);
        let worker_count = pool.worker_count();
        let version = Version::new();
        let inner_pool = pool.clone();
        let job = pool
            .submit_at(Class::Interactive, "stale fan_out checkpoints", version.next(), move || {
                version.bump();
                assert!(checkpoint().is_err(), "the job sees its stale ticket");
                let first_items = std::sync::Barrier::new(worker_count);
                let workers = Mutex::new(std::collections::HashSet::new());
                let checked = AtomicUsize::new(0);
                let ran = AtomicUsize::new(0);
                inner_pool.fan_out(10_000, |i| {
                    if i < worker_count {
                        workers.lock().unwrap().insert(std::thread::current().id());
                        without_permit(|| {
                            first_items.wait();
                        });
                    }
                    checked.fetch_add(1, Ordering::Relaxed);
                    if checkpoint().is_ok() {
                        ran.fetch_add(1, Ordering::Relaxed);
                    }
                });
                (
                    checked.into_inner(),
                    ran.into_inner(),
                    workers.into_inner().unwrap().len(),
                )
            })
            .unwrap();
        let (checked, ran, workers) = worker_join(job).unwrap();
        assert_eq!(workers, worker_count, "every worker checks the ticket");
        assert_eq!(checked, 10_000, "every index is visited");
        assert_eq!(ran, 0, "no item runs after the version bump");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn fan_out_runs_every_index_after_its_job_goes_stale() {
        // A non-cancellable map inside a job a newer version made stale still gets every
        // result: fan_out never drops indices (an app's par::map panicked on one).
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(3);
        let version = Version::new();
        let (inner_pool, inner_version) = (pool.clone(), version.clone());
        let job = pool
            .submit_at(Class::Visible, "stale fan_out", version.next(), move || {
                inner_version.bump();
                assert!(checkpoint().is_err(), "the job is stale before its fan-out");
                let runs: Vec<AtomicUsize> = (0..256).map(|_| AtomicUsize::new(0)).collect();
                inner_pool.fan_out(runs.len(), |i| {
                    runs[i].fetch_add(1, Ordering::Relaxed);
                });
                runs.iter().map(|r| r.load(Ordering::Relaxed)).collect::<Vec<_>>()
            })
            .unwrap();
        assert_eq!(worker_join(job).unwrap(), vec![1; 256], "every index exactly once");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn fan_out_completes_with_a_saturated_pool_and_from_a_worker() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        wait_for("workers to start", || {
            pool.inner.started.load(Ordering::Acquire) == 2
        });
        let sum = Arc::new(AtomicU64::new(0));
        let worker_pool = pool.clone();
        let worker_sum = sum.clone();
        let spawner = ThreadSpawner::for_current_thread(3);
        let batch = spawner
            .spawn_worker(ThreadOptions::default(), move || {
                let seen = Mutex::new(Vec::new());
                worker_pool.fan_out(1000, |index| {
                    worker_sum.fetch_add(index as u64, Ordering::Relaxed);
                    seen.lock().unwrap().push(index);
                });
                let mut seen = seen.into_inner().unwrap();
                seen.sort_unstable();
                seen
            })
            .unwrap();
        let seen = worker_join(batch).unwrap();
        assert_eq!(seen, (0..1000).collect::<Vec<_>>());
        assert_eq!(sum.load(Ordering::Relaxed), 499_500);

        // Every worker blocked: the caller still finishes the whole batch.
        let mut releases = Vec::new();
        let mut blockers = Vec::new();
        let (started_tx, started_rx) = mpsc::channel();
        for _ in 0..2 {
            let (release_tx, release_rx) = mpsc::channel();
            releases.push(release_tx);
            blockers.push(
                pool.submit(Class::Visible, gate_job(started_tx.clone(), release_rx))
                    .unwrap(),
            );
        }
        started_rx.recv_timeout(NOTHING_MOVES).unwrap();
        started_rx.recv_timeout(NOTHING_MOVES).unwrap();
        let saturated_pool = pool.clone();
        let saturated = spawner
            .spawn_worker(ThreadOptions::default(), move || {
                let count = AtomicUsize::new(0);
                let _context = JobGuard::enter(
                    Class::Interactive,
                    "saturated caller",
                    Ticket::none(),
                    CancellationToken::new(),
                    None,
                    None,
                    saturated_pool.budget(),
                );
                saturated_pool.fan_out(64, |_| {
                    count.fetch_add(1, Ordering::Relaxed);
                });
                count.into_inner()
            })
            .unwrap();
        assert_eq!(worker_join(saturated).unwrap(), 64);
        for release in releases {
            release.send(1).unwrap();
        }
        for blocker in blockers {
            worker_join(blocker).unwrap();
        }
        // The cancelled helpers drained cleanly; the pool is still usable.
        assert_eq!(
            worker_join(pool.submit(Class::Visible, || 8).unwrap()).unwrap(),
            8
        );
        // A job finds its own pool without a handle (`of_current_worker`) and spreads over it; a
        // thread outside the pool (this test's, the spawner's) finds none.
        assert!(TaskPool::of_current_worker().is_none(), "the test thread is no pool worker");
        let outside = spawner.spawn_worker(ThreadOptions::default(), || TaskPool::of_current_worker().is_none()).unwrap();
        assert!(worker_join(outside).unwrap(), "a thread the pool does not own is no pool worker");
        let pool_at = Arc::as_ptr(&pool.inner) as usize;
        let found = pool
            .submit(Class::Background, move || {
                let own = TaskPool::of_current_worker().expect("a job's worker knows its pool");
                let count = AtomicUsize::new(0);
                own.fan_out(64, |_| {
                    count.fetch_add(1, Ordering::Relaxed);
                });
                (Arc::as_ptr(&own.inner) as usize == pool_at, count.into_inner())
            })
            .unwrap();
        assert_eq!(worker_join(found).unwrap(), (true, 64), "the job's own pool, every index run");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_job_on_a_ui_thread_takes_no_token() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let budget = BudgetHandle::of_cores(2);
        let pool = test_pool_on(1, budget.clone());
        let count = budget.cores() as usize;
        let held = HeldTokens::new(&budget, count, "token holder");
        let caller_pool = pool.clone();
        let caller = std::thread::spawn(move || {
            makepad_cpu_budget::set_ui_thread();
            let items = AtomicUsize::new(0);
            caller_pool.fan_out(3, |_| {
                assert_eq!(current_class(), Some(Class::Background), "each item runs in the caller's job");
                items.fetch_add(1, Ordering::Relaxed);
            });
            items.into_inner()
        });
        // With one worker the fan-out queues no helpers, so only the caller could be waiting.
        wait_for("the marked caller to finish or request a token", || {
            caller.is_finished() || !budget.tokens().waiting.is_empty()
        });
        let tokens = budget.tokens();
        drop(held);
        let items = caller.join().unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
        assert!(tokens.waiting.is_empty(), "the marked caller waited for admission");
        assert_eq!(items, 3, "the fan-out must complete every item");
        assert_eq!(tokens.holders.len(), count, "all of the holder's rows must remain");
        assert!(tokens.holders.iter().all(|row| row.label == "token holder" && !row.lent), "only the holder's running rows may remain");
    }

    /// The class every item of a 64-item spread from the calling thread ran at: `fan_out`'s, or
    /// `fan_out_as`'s naming `class`.
    fn spread_classes(pool: &TaskPool, class: Option<Class>) -> Vec<Option<Class>> {
        let seen = Mutex::new(Vec::new());
        let item = |_: usize| seen.lock().unwrap().push(current_class());
        match class {
            Some(class) => pool.fan_out_as(class, usize::MAX, 64, item),
            None => pool.fan_out(64, item),
        }
        seen.into_inner().unwrap()
    }

    /// The calling thread's OS priority as the pool could set it: Linux nice and scheduling policy
    /// (fields 19 and 41 of /proc/thread-self/stat, the thread's /proc/self/task/<tid>/stat), the
    /// QoS rank on Apple targets.
    fn os_priority() -> (i64, i64) {
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read_to_string("/proc/thread-self/stat").expect("the thread's stat reads");
            let fields: Vec<&str> = stat[stat.rfind(')').expect("the stat names its thread") + 2..].split(' ').collect();
            // `fields` starts at field 3 (the state)
            (fields[16].parse().expect("nice"), fields[38].parse().expect("policy"))
        }
        #[cfg(target_vendor = "apple")]
        {
            (thread_rank() as i64, 0)
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        {
            (0, 0)
        }
    }

    #[test]
    fn a_fan_out_from_outside_the_pool_runs_at_the_class_it_names() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        wait_for("workers to start", || {
            pool.inner.started.load(Ordering::Acquire) == 2
        });
        let own_pool = pool.clone();
        let spawner = ThreadSpawner::for_current_thread(1);
        let own = spawner
            .spawn_worker(ThreadOptions::default(), move || {
                let plain = spread_classes(&own_pool, None);
                let named = spread_classes(&own_pool, Some(Class::Visible));
                (plain, named, current_class())
            })
            .unwrap();
        let (plain, named, after) = worker_join(own).unwrap();
        // A plain std thread's own OS priority never changes: neither its spread at Background nor
        // one at a named class moves it (a Linux thread could not climb back).
        let std_pool = pool.clone();
        let (before, plain_std, named_std, later) = std::thread::spawn(move || {
            let before = os_priority();
            let plain = spread_classes(&std_pool, None);
            let named = spread_classes(&std_pool, Some(Class::Visible));
            (before, plain, named, os_priority())
        }).join().unwrap();
        assert!(plain_std.iter().all(|c| *c == Some(Class::Background)) && named_std.iter().all(|c| *c == Some(Class::Visible)), "a std thread's spreads run at their classes: {plain_std:?} {named_std:?}");
        assert_eq!(later, before, "a std thread that fans out keeps its OS priority (nice and policy, or QoS rank)");
        assert!(plain.len() == 64 && plain.iter().all(|c| *c == Some(Class::Background)), "a plain spread from the app's own thread runs at Background: {plain:?}");
        assert!(named.len() == 64 && named.iter().all(|c| *c == Some(Class::Visible)), "a spread from the app's own thread that names Visible runs at Visible, its helpers too: {named:?}");
        assert_eq!(after, None, "the thread is outside the pool's jobs once its spreads return");

        let job_pool = pool.clone();
        let job = pool.submit(Class::Background, move || spread_classes(&job_pool, Some(Class::Visible))).unwrap();
        let in_job = worker_join(job).unwrap();
        assert!(in_job.len() == 64 && in_job.iter().all(|c| *c == Some(Class::Background)), "a Background job's spread stays at its class whatever it names: {in_job:?}");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_job_helping_another_budgets_pool_keeps_each_permit_on_its_own_budget() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let a = test_pool(1);
        let b = test_pool(1);
        let a_budget = a.budget().clone();
        let b_budget = b.budget().clone();
        let nested_pool = b.clone();
        let job = a.submit(Class::Visible, move || {
            let before = a_budget.tokens();
            let during = OnceLock::new();
            let panic = catch_unwind(AssertUnwindSafe(|| {
                nested_pool.fan_out_on(1, 2, |i| {
                    if i == 1 {
                        panic!("item 1");
                    }
                    assert!(during.set((a_budget.tokens(), b_budget.tokens(), checkpoint().is_ok())).is_ok(), "item 0 must run only once");
                });
            })).expect_err("the caller must catch the second item's panic");
            assert_eq!(&*panic_report(panic).message, "item 1", "the panic must come from item 1");
            let (outer, inner, checked) = during.into_inner().expect("the caller must run item 0");
            assert_eq!((before.holders.len(), before.running), (1, 1), "the outer job must start with one running holder on a");
            assert!(!before.holders[0].lent, "a's initial token must be running");
            assert_eq!((outer.holders.len(), outer.running), (1, 0), "a must retain its row and free its token during the nested job");
            assert!(outer.holders[0].lent, "a must lend its token while the caller runs on b");
            assert_eq!((inner.holders.len(), inner.running), (1, 1), "the nested job must hold its own running row on b");
            assert!(!inner.holders[0].lent, "the nested job must run on b's token");
            assert!(checked, "item 0 must checkpoint on b");

            let restored = a_budget.tokens();
            assert_eq!((restored.holders.len(), restored.running), (1, 1), "unwinding must leave a's row running with the outer job");
            assert!(!restored.holders[0].lent, "unwinding must take back a's token");
            assert_eq!(b_budget.tokens().running, 0, "unwinding must release b's permit");
            assert!(checkpoint().is_ok(), "the restored job must checkpoint on a");
            assert_eq!(current_class(), Some(Class::Visible), "the restored job must run at Visible");
        }).unwrap();
        worker_join(job).expect("the outer job must finish after catching the nested panic");
        for (pool, idle) in [(&a, "a to release its last permit"), (&b, "b to release its last permit")] {
            wait_for(idle, || {
                let tokens = pool.budget().tokens();
                tokens.running == 0 && tokens.holders.is_empty() && tokens.waiting.is_empty()
            });
            worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
        }
    }

    #[test]
    fn a_cx_that_ends_leaves_the_process_pool_to_the_others() {
        in_own_budget!(a_cx_that_ends_leaves_the_process_pool_to_the_others);
        let budget = process_test_budget();
        let mut ending = crate::Cx::new(Box::new(|_, _| {}));
        let going_on = crate::Cx::new(Box::new(|_, _| {}));
        let (ended, pool) = (ending.task_pool(), going_on.task_pool());
        assert_eq!(pool.budget().id(), budget.id(), "Cx must use the process budget");
        ending.call_event_handler(&crate::event::Event::Shutdown);
        assert!(!ended.is_open(), "its own jobs are over");
        assert!(pool.is_open(), "the other Cx's are not");
        assert_eq!(worker_join(pool.submit(Class::Visible, || 5).unwrap()).unwrap(), 5);
    }

    #[test]
    fn dropping_the_last_handle_closes_the_pool() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        wait_for("workers to start", || {
            pool.inner.started.load(Ordering::Acquire) == 2
        });
        let shutdown = pool.shutdown_handle();
        let clone = pool.clone();
        drop(pool);
        assert!(clone.is_open(), "a live handle keeps the pool open");
        drop(clone);
        worker_join(shutdown).unwrap();
    }

    #[test]
    fn scheduler_at_interval_and_cancel() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let spawner = ThreadSpawner::for_current_thread(2);
        let scheduler = Scheduler::new(spawner).unwrap();
        let (at_tx, at_rx) = mpsc::channel();
        let at_deadline = Cx::monotonic_now() + 0.01;
        let _at = scheduler
            .at(at_deadline, CancellationToken::new(), move || {
                at_tx.send(()).unwrap();
            })
            .unwrap();
        run_scheduler_due(&scheduler.state, at_deadline + 0.001);
        at_rx.try_recv().unwrap();

        let (tick_tx, tick_rx) = mpsc::channel();
        let interval = scheduler
            .interval(
                Duration::from_millis(5),
                MissedTick::CoalesceOne,
                CancellationToken::new(),
                move || {
                    let _ = tick_tx.send(());
                },
            )
            .unwrap();
        run_scheduler_due(&scheduler.state, Cx::monotonic_now() + 1.0);
        tick_rx.try_recv().unwrap();
        interval.cancel();
        run_scheduler_due(&scheduler.state, Cx::monotonic_now() + 2.0);
        assert!(tick_rx.try_recv().is_err());
    }

    #[test]
    fn web_worker_bookkeeping_terminal_events_prune() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = WebWorkerBookkeeping::default();
        assert!(state.request(7));
        assert!(!state.request(7));
        assert!(state.started(7));
        assert!(!state.started(7));
        assert!(!state.terminal(7, WebWorkerTerminal::FailedToStart));
        assert!(state.terminal(7, WebWorkerTerminal::Finished));
        assert!(!state.terminal(7, WebWorkerTerminal::Finished));
        assert!(state.request(8));
        assert!(state.terminal(8, WebWorkerTerminal::FailedToStart));
        assert!(state.request(9));
        assert!(state.started(9));
        assert!(state.terminal(9, WebWorkerTerminal::Trapped));
        assert_eq!(state.len(), 0);
    }

    #[test]
    fn to_ui_oneshot_completes_once() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let (sender, receiver) = to_ui_oneshot();
        sender.send(23).unwrap();
        assert_eq!(receiver.try_recv().unwrap(), 23);
        assert!(receiver.try_recv().is_err());
    }
    #[test]
    fn classes_are_prioritized_and_fifo_within_each_class() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        assert!(Class::Interactive > Class::Visible && Class::Visible > Class::Background);
        let pool = test_pool(1);
        let (began, started) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let running = pool
            .submit(Class::Interactive, gate_job(began, released))
            .unwrap();
        started.recv().unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut jobs = Vec::new();
        for class in [Class::Background, Class::Visible, Class::Interactive] {
            for i in 0..3 {
                let order = order.clone();
                jobs.push(
                    pool.submit(class, move || {
                        assert_eq!(current_class(), Some(class));
                        order.lock().unwrap().push((class, i));
                    })
                    .unwrap(),
                );
            }
        }
        release.send(0).unwrap();
        worker_join(running).unwrap();
        for job in jobs {
            worker_join(job).unwrap();
        }
        let expected: Vec<_> = [Class::Interactive, Class::Visible, Class::Background]
            .into_iter()
            .flat_map(|c| (0..3).map(move |i| (c, i)))
            .collect();
        assert_eq!(*order.lock().unwrap(), expected);
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn stale_ticket_is_cancelled_without_running() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        let version = Version::new();
        let stale = version.next();
        let latest = version.next();
        assert!(stale.is_stale());
        assert!(!latest.is_stale());
        let job = pool
            .submit_at(Class::Visible, "stale", stale, || panic!("stale job ran"))
            .unwrap();
        assert_eq!(worker_join(job), Err(TaskError::Cancelled));
        version.bump();
        assert!(latest.is_stale());
        assert!(!Ticket::none().is_stale());
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn cancellation_and_version_changes_reach_running_checkpoints() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        assert!(checkpoint().is_ok(), "a checkpoint outside a pool job must succeed");
        assert!(checkpoint_when_due().is_ok(), "a poll outside a pool job must succeed");
        assert_eq!(current_class(), None, "the calling thread must be outside a pool job");
        let pool = test_pool(1);
        for supersede in [false, true] {
            let version = Version::new();
            let (started, began) = mpsc::channel();
            let (go, wait) = mpsc::channel();
            let job = pool
                .submit_at(Class::Visible, "checkpoint", version.next(), move || {
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                    let immediate = checkpoint().is_err();
                    wait_for("the stale job's next checkpoint to be due", checkpoint_due);
                    (immediate, checkpoint_when_due().is_err(), checkpoint_when_due().is_err())
                })
                .unwrap();
            began.recv().unwrap();
            if supersede {
                version.bump();
            } else {
                job.cancel();
            }
            go.send(()).unwrap();
            let (immediate, when_due, again) = worker_join(job).unwrap();
            assert!(immediate, "an explicit checkpoint must report the stale job (supersede={supersede})");
            assert!(when_due, "the first due poll must report the stale job (supersede={supersede})");
            assert!(again, "a reported stale result must not be consumed: the next poll reports it too (supersede={supersede})");
        }
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn strand_preserves_submit_order_across_classes_and_stale_jobs() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(3);
        let strand = Strand::with_state(&pool, "ordered", Vec::<usize>::new());
        let (started, began) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let first = strand.submit(Class::Visible, Ticket::none(), move |_| {
            started.send(()).unwrap();
            wait.recv().unwrap();
        });
        began.recv().unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut jobs = Vec::new();
        let version = Version::new();
        let ticket = version.next();
        version.bump();
        let stale = strand.submit(Class::Interactive, ticket, |_| {
            panic!("stale strand job ran")
        });
        // in the order they came, each at its class or that of a more urgent one behind it
        for (i, (class, runs_at)) in [
            (Class::Background, Class::Interactive),
            (Class::Interactive, Class::Interactive),
            (Class::Visible, Class::Visible),
        ]
        .into_iter()
        .enumerate()
        {
            let order = order.clone();
            jobs.push(strand.submit(class, Ticket::none(), move |state| {
                assert_eq!(current_class(), Some(runs_at));
                assert!(checkpoint().is_ok());
                state.push(i);
                order.lock().unwrap().push(i);
            }));
        }
        go.send(()).unwrap();
        worker_join(first).unwrap();
        assert_eq!(worker_join(stale), Err(TaskError::Cancelled));
        for job in jobs {
            worker_join(job).unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [0, 1, 2]);
        let panicked = strand.submit(Class::Visible, Ticket::none(), |state| {
            assert_eq!(*state, [0, 1, 2]);
            state.push(3);
            panic!("owner state survives unwind");
        });
        assert!(matches!(worker_join(panicked), Err(TaskError::Panicked(_))));
        let after = strand.submit(Class::Visible, Ticket::none(), |state| state.clone());
        assert_eq!(worker_join(after).unwrap(), [0, 1, 2, 3]);
        drop(strand);
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn scope_borrows_and_helps_when_the_only_worker_is_its_caller() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        let child_pool = pool.clone();
        let job = pool
            .submit(Class::Visible, move || {
                let mut a = 0;
                let mut b = 0;
                child_pool.scope(|s| {
                    s.spawn(|| {
                        a = 7;
                        assert_eq!(current_class(), Some(Class::Visible));
                    });
                    let child = s.spawn(|| {
                        b = 11;
                        13
                    });
                    assert_eq!(child.join().unwrap(), 13);
                    s.spawn(|| {
                        s.spawn(|| assert!(checkpoint().is_ok()));
                    });
                });
                (a, b)
            })
            .unwrap();
        assert_eq!(worker_join(job).unwrap(), (7, 11));
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn scope_and_fan_out_wait_for_borrows_on_panic() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let child_pool = pool.clone();
        let job = pool
            .submit(Class::Visible, move || {
                let count = AtomicUsize::new(0);
                assert!(catch_unwind(AssertUnwindSafe(|| child_pool.scope(|s| {
                    s.spawn(|| {
                        count.fetch_add(1, Ordering::Relaxed);
                    });
                    panic!("scope body");
                })))
                .is_err());
                assert_eq!(count.load(Ordering::Relaxed), 1);
                assert!(
                    catch_unwind(AssertUnwindSafe(|| child_pool.fan_out(100, |i| {
                        if i == 3 {
                            panic!("batch item");
                        }
                        count.fetch_add(1, Ordering::Relaxed);
                    })))
                    .is_err()
                );
            })
            .unwrap();
        worker_join(job).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// A higher-class job queued while every worker runs a lower class's fan-out starts at a
    /// helper's next item boundary, not once the fan-out ends: with no worker free, nothing
    /// admits it, so the helpers cannot learn of it from the budget.
    #[test]
    fn fan_out_helpers_leave_for_a_queued_higher_class_job() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        const WORKERS: usize = 2;
        const ITEMS: usize = 64;
        #[derive(Default)]
        struct State {
            entered: usize,
            let_go: usize,
            interactive_at: Option<usize>,
        }
        let pool = test_pool(WORKERS);
        let state = Together::new(State::default());
        let ending = state.clone();
        let _end = AtEnd(move || ending.change(|s| s.let_go = ITEMS));
        let (inner_pool, items) = (pool.clone(), state.clone());
        let batch = pool
            .submit(Class::Visible, move || {
                inner_pool.fan_out(ITEMS, |i| {
                    items.change(|s| s.entered += 1);
                    drop(items.until("its turn", |s| i < s.let_go));
                });
            })
            .unwrap();
        drop(state.until("the fan-out on both workers", |s| s.entered == WORKERS));
        let starts = state.clone();
        let interactive = pool
            .submit(Class::Interactive, move || starts.change(|s| s.interactive_at = Some(s.entered)))
            .unwrap();
        state.change(|s| s.let_go = WORKERS);
        let at = state.until("the Interactive job, or both workers on their next item", |s| s.interactive_at.is_some() || s.entered == 2 * WORKERS).interactive_at;
        assert!(at.is_some(), "both workers took another item of the Visible fan-out while the Interactive job waited");
        state.change(|s| s.let_go = ITEMS);
        worker_join(interactive).unwrap();
        worker_join(batch).unwrap();
        assert_eq!(state.until("the items", |_| true).entered, ITEMS, "every item ran");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// An Interactive job starts while a long Visible job that only checkpoints holds every worker
    /// that takes it, and another Visible job waits: the reserve's worker runs it, and only it. A
    /// checkpoint yields a job's permit, never its thread, so with no reserve the Interactive job
    /// would wait for the Visible job's end.
    #[test]
    fn an_interactive_job_starts_while_long_visible_jobs_hold_every_worker() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        #[derive(Default)]
        struct State {
            visible_started: usize,
            interactive_ran: bool,
        }
        let budget = BudgetHandle::of_cores(POOL_TEST_CORES as u32);
        let pool = TaskPool::create_with(ThreadSpawner::for_current_thread(3), 1, interactive_reserve(&budget), budget).unwrap();
        assert_eq!(pool.worker_count(), 1, "a split of work is sized by the workers that take every class");
        let state = Together::new(State::default());
        let released = Arc::new(AtomicBool::new(false));
        let _end = AtEnd({
            let released = released.clone();
            move || released.store(true, Ordering::Release)
        });
        let long_visible = || {
            let (state, released) = (state.clone(), released.clone());
            pool.submit(Class::Visible, move || {
                state.change(|s| s.visible_started += 1);
                while !released.load(Ordering::Acquire) {
                    let _ = checkpoint();
                    std::thread::yield_now();
                }
            })
            .unwrap()
        };
        let first = long_visible();
        drop(state.until("the long Visible job on the worker", |s| s.visible_started == 1));
        let second = long_visible();
        let starts = state.clone();
        let interactive = pool.submit(Class::Interactive, move || starts.change(|s| s.interactive_ran = true)).unwrap();
        let seen = state.until("the Interactive job, with the long Visible job on the worker", |s| s.interactive_ran);
        assert_eq!(seen.visible_started, 1, "the reserve's worker took a Visible job");
        drop(seen);
        released.store(true, Ordering::Release);
        worker_join(interactive).unwrap();
        worker_join(first).unwrap();
        worker_join(second).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// `most` counts the caller: the rest of the pool stays free for other work.
    #[test]
    fn a_fan_out_on_few_workers_leaves_the_others_free() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        const WORKERS: usize = 4;
        const ITEMS: usize = 64;
        #[derive(Default)]
        struct State {
            entered: usize,
            let_go: usize,
            other: bool,
        }
        let pool = test_pool(WORKERS);
        let state = Together::new(State::default());
        let ending = state.clone();
        let _end = AtEnd(move || ending.change(|s| s.let_go = ITEMS));
        let (inner_pool, items) = (pool.clone(), state.clone());
        let batch = pool
            .submit(Class::Visible, move || {
                inner_pool.fan_out_on(2, ITEMS, |i| {
                    items.change(|s| s.entered += 1);
                    drop(items.until("its turn", |s| i < s.let_go));
                });
            })
            .unwrap();
        drop(state.until("the fan-out on its two workers", |s| s.entered == 2));
        // a worker is free for this while each of the two holds an item
        let others = state.clone();
        let other = pool.submit(Class::Visible, move || others.change(|s| s.other = true)).unwrap();
        let at = state.until("the other job", |s| s.other);
        assert_eq!(at.entered, 2, "the fan-out took more than its two workers");
        drop(at);
        state.change(|s| s.let_go = ITEMS);
        worker_join(other).unwrap();
        worker_join(batch).unwrap();
        assert_eq!(state.until("the items", |_| true).entered, ITEMS, "every item ran");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// A job of a fan-out's own class queued behind it starts at a helper's next item boundary,
    /// not when the fan-out ends. Each item holds until it is let go: past one round of items, a
    /// fan-out that keeps its workers is on the next item on every worker, with the job queued.
    #[test]
    fn a_fan_out_gives_a_worker_to_a_job_of_its_class_queued_behind_it() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        const WORKERS: usize = 4;
        const ITEMS: usize = 64;
        #[derive(Default)]
        struct State {
            entered: usize,
            let_go: usize,
            behind_at: Option<usize>,
        }
        let pool = test_pool(WORKERS);
        let state = Together::new(State::default());
        let ending = state.clone();
        let _end = AtEnd(move || ending.change(|s| s.let_go = ITEMS));
        let (inner_pool, items) = (pool.clone(), state.clone());
        let batch = pool
            .submit(Class::Visible, move || {
                inner_pool.fan_out(ITEMS, |i| {
                    items.change(|s| s.entered += 1);
                    drop(items.until("its turn", |s| i < s.let_go));
                });
            })
            .unwrap();
        drop(state.until("the fan-out on every worker", |s| s.entered == WORKERS));
        let starts = state.clone();
        let behind = pool.submit(Class::Visible, move || starts.change(|s| s.behind_at = Some(s.entered))).unwrap();
        state.change(|s| s.let_go = WORKERS);
        let at = state.until("the job behind, or every worker on its next item", |s| s.behind_at.is_some() || s.entered == 2 * WORKERS).behind_at;
        assert!(at.is_some(), "every worker took another item of the fan-out while a job of its class waited");
        state.change(|s| s.let_go = ITEMS);
        worker_join(behind).unwrap();
        worker_join(batch).unwrap();
        assert_eq!(state.until("the items", |_| true).entered, ITEMS, "every item ran");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// Two fan-outs of a class end up on half the workers each, whichever came first, and at their
    /// parts they stop trading workers. Each item holds until the round ends, so a round's end
    /// reads where every worker went. No job stays counted once all ended.
    #[test]
    fn fan_outs_of_a_class_share_its_workers_and_rest_at_their_parts() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        const WORKERS: usize = 6;
        #[derive(Default)]
        struct State {
            round: usize,
            /// Items each fan-out entered this round, one per worker on it.
            held: [usize; 2],
            ended: bool,
        }
        let pool = test_pool(WORKERS);
        let state = Together::new(State::default());
        let ending = state.clone();
        let _end = AtEnd(move || ending.change(|s| s.ended = true));
        let fan = |which: usize| {
            let (inner_pool, state) = (pool.clone(), state.clone());
            pool.submit(Class::Visible, move || {
                inner_pool.fan_out(100_000, |_| {
                    let round = state.change(|s| {
                        s.held[which] += 1;
                        s.round
                    });
                    drop(state.until("the round's end", |s| s.round != round || s.ended));
                });
            })
            .unwrap()
        };
        let next_round = || {
            state.change(|s| {
                s.round += 1;
                s.held = [0, 0];
            });
            state.until("every worker on an item", |s| s.held[0] + s.held[1] == WORKERS).held
        };
        let a = fan(0);
        drop(state.until("the first on every worker", |s| s.held[0] == WORKERS));
        let b = fan(1);
        // a worker moves in a round, so far fewer rounds than this; the first alone keeps them all
        let rounds = (0..100).position(|_| next_round() == [WORKERS / 2, WORKERS / 2]);
        assert!(rounds.is_some(), "100 rounds of items and each fan-out is not on its part");
        let before = pool.inner.completed.load(Ordering::SeqCst);
        for _ in 0..20 {
            next_round();
        }
        let traded = pool.inner.completed.load(Ordering::SeqCst) - before;
        // 4 helpers leave each round if they trade; a permit's yield on a loaded box ends a few
        assert!(traded < 40, "at their parts they do not trade workers at every item: {traded} helpers ended in 20 rounds");
        state.change(|s| s.ended = true);
        worker_join(a).unwrap();
        worker_join(b).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
        let shares = &pool.inner.shares[Class::Visible.budget() as usize];
        assert_eq!(
            (shares.groups.load(Ordering::SeqCst), shares.workers.load(Ordering::SeqCst), shares.queued.load(Ordering::SeqCst)),
            (0, 0, 0),
            "no job stays counted"
        );
    }

    /// A group's part, by the counts alone, on 7 workers.
    #[test]
    fn a_group_gives_up_workers_only_past_its_part() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(7);
        let inner = &pool.inner;
        let class = Class::Visible.budget() as usize;
        let (a, b) = (Share::new(inner, Class::Visible), Share::new(inner, Class::Visible));
        let on = |share: &Arc<Share>, n: usize| (0..n).map(|_| ShareJob::running(share.clone())).collect::<Vec<_>>();
        let helper = |share: &Arc<Share>| {
            inner.queued[class].fetch_add(1, Ordering::Relaxed);
            ShareJob::queued(share.clone())
        };
        let plain = |n: isize| {
            if n > 0 {
                inner.queued[class].fetch_add(n as usize, Ordering::Relaxed);
            } else {
                inner.queued[class].fetch_sub(n.unsigned_abs(), Ordering::Relaxed);
            }
        };
        let mut a_on = on(&a, 7);
        assert!(!inner.over_share(&a), "nothing waits");
        let a_helper = helper(&a);
        assert!(!inner.over_share(&a), "only its own helper waits");
        plain(1);
        assert!(inner.over_share(&a), "a job of no group waits behind a group on all of the workers");
        a_on.truncate(4);
        assert!(!inner.over_share(&a), "4 of 7 is its part, with the rest for the jobs of no group");
        plain(-1);
        // a second fan-out, from a worker the first gave up
        a_on.truncate(6);
        let mut b_on = on(&b, 1);
        let b_helper = helper(&b);
        assert!(inner.over_share(&a), "its part of what they hold is 4, not 6");
        assert!(!inner.over_share(&b), "1 is below its part");
        a_on.truncate(4);
        b_on.extend(on(&b, 2));
        assert!(!inner.over_share(&a) && !inner.over_share(&b), "4 and 3 on 7: at rest, no worker trades");
        plain(1);
        assert!(inner.over_share(&a), "three sharers: 3 each");
        assert!(!inner.over_share(&b), "3 is its part");
        plain(-1);
        drop((a_on, b_on, a_helper, b_helper));
        inner.queued[class].fetch_sub(2, Ordering::Relaxed);
        let shares = &inner.shares[class];
        assert_eq!(
            (shares.groups.load(Ordering::Relaxed), shares.workers.load(Ordering::Relaxed), shares.queued.load(Ordering::Relaxed)),
            (0, 0, 0),
            "no job stays counted"
        );
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// A scope's job taking task after task learns that a job of its class waits while its scope
    /// holds more than its part of the workers, and not for its scope's own queued job. The test
    /// asks the jobs at their task boundaries and reads their answers.
    #[test]
    fn a_scope_job_learns_a_job_of_its_class_waits_past_its_scopes_part() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        #[derive(Default)]
        struct State {
            on: usize,
            asked: usize,
            answered: usize,
            left: usize,
            behind: bool,
            ended: bool,
        }
        let pool = test_pool(4);
        let state = Together::new(State::default());
        let ending = state.clone();
        let _end = AtEnd(move || ending.change(|s| s.ended = true));
        let (inner_pool, jobs) = (pool.clone(), state.clone());
        let lead = pool
            .submit(Class::Visible, move || {
                inner_pool.scope(|s| {
                    // on the three workers beside this one, and one queued behind them
                    for _ in 0..4 {
                        let state = jobs.clone();
                        s.spawn(move || {
                            let mut seen = state.change(|s| {
                                s.on += 1;
                                s.asked
                            });
                            loop {
                                {
                                    let s = state.until("a question", |s| s.asked != seen || s.ended);
                                    if s.ended {
                                        return;
                                    }
                                    seen = s.asked;
                                }
                                let leave = over_share_in_pool() && worker_wanted();
                                state.change(|s| {
                                    s.answered += 1;
                                    s.left += leave as usize;
                                    s.on -= leave as usize;
                                });
                                if leave {
                                    return;
                                }
                            }
                        });
                    }
                    // leaving this closure would run the queued one here
                    without_permit(|| drop(jobs.until("the test's end", |s| s.ended)));
                });
            })
            .unwrap();
        drop(state.until("the scope on three workers", |s| s.on == 3));
        let ask = || {
            let on = state.change(|s| {
                s.asked += 1;
                s.answered = 0;
                s.on
            });
            state.until("the jobs' answers", |s| s.answered >= on).left
        };
        assert_eq!(ask(), 0, "its own queued job asks for no worker");
        let starts = state.clone();
        let behind = pool.submit(Class::Visible, move || starts.change(|s| s.behind = true)).unwrap();
        assert!(ask() >= 1, "every worker stays on its scope while a job of its class waits");
        // the first to leave may start the scope's own queued job, so more than one left
        drop(state.until("the job behind", |s| s.behind));
        worker_join(behind).unwrap();
        state.change(|s| s.ended = true);
        worker_join(lead).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// A crew helper (a job taking task after task on a worker) learns at its task boundary that a
    /// higher-class job waits for a worker, though no permit waits: every worker is busy. Before
    /// it, an Interactive job waited 8 s behind 14 Visible helpers that checkpointed
    /// every few ms. This test checks that the pool's queue alone can make `worker_wanted` true.
    #[test]
    fn a_long_job_learns_a_higher_class_job_waits_for_its_worker() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        fn pool_wants_worker() -> bool {
            current_class().is_some_and(higher_queued_in_pool)
        }
        let pool = test_pool(1);
        let (started, on_worker) = mpsc::channel();
        let (queued, boundary) = mpsc::channel();
        let helper = pool
            .submit(Class::Visible, move || {
                let before = pool_wants_worker();
                started.send(()).unwrap();
                // its next task boundary comes after the Interactive job was queued
                boundary.recv().unwrap();
                (before, pool_wants_worker() && worker_wanted())
            })
            .unwrap();
        on_worker.recv().unwrap();
        let interactive = pool.submit(Class::Interactive, pool_wants_worker).unwrap();
        queued.send(()).unwrap();
        let (before, learned) = worker_join(helper).unwrap();
        assert!(!before, "nothing waited in the pool when the helper started");
        assert!(learned, "the helper learns at its task boundary that a higher-class job waits for its worker");
        assert!(!worker_join(interactive).unwrap(), "the Interactive job itself is not asked to leave");
        assert!(!worker_wanted(), "off a pool worker, with no job, nothing is wanted");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// A fan-out ends when its items are done. A helper that finished its item and then
    /// waits at its checkpoint for a permit (the budget is full: a higher class holds it)
    /// borrows nothing, so the caller does not wait for it. Before, the caller slept until
    /// that helper was admitted again and found no index left: a cold load's texture encodes
    /// spent 13.8 s of 32.7 s in fan-outs waiting like that.
    #[test]
    fn a_fan_out_returns_when_its_items_are_done_not_when_its_helpers_are_admitted() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let child_pool = pool.clone();
        let job = pool
            .submit(Class::Background, move || {
                let caller = std::thread::current().id();
                let helper_in_item = AtomicBool::new(false);
                let helper_done = AtomicBool::new(false);
                let pressure_ready = AtomicBool::new(false);
                let ran = AtomicUsize::new(0);
                // Set once the budget is given back: the fan-out must have returned before.
                let released = Arc::new(AtomicBool::new(false));
                let pressure = Arc::new(Mutex::new(None));
                let watchdog = Mutex::new(None);
                child_pool.fan_out(2, |_| {
                    ran.fetch_add(1, Ordering::SeqCst);
                    if std::thread::current().id() == caller {
                        wait_for("the helper to take the other item", || helper_in_item.load(Ordering::Acquire));
                        // Fill the budget and let a higher class wait for a permit: the
                        // helper's next checkpoint gives its permit up and waits for one.
                        let budget = child_pool.budget();
                        let held = HeldTokens::new(budget, (budget.cores() as usize).saturating_sub(2), "fan-out occupant");
                        let (release, wait_release) = mpsc::channel::<()>();
                        let waiter_budget = budget.clone();
                        let waiter = std::thread::spawn(move || {
                            let permit = waiter_budget.admit(makepad_cpu_budget::VISIBLE, makepad_cpu_budget::APP, "fan-out waiter");
                            let _ = wait_release.recv();
                            waiter_budget.release(permit);
                        });
                        let permit = JOB.with(|j| j.borrow().as_ref().unwrap().permit.unwrap());
                        wait_for("a higher class waiting for a permit", || budget.should_yield(permit));
                        *pressure.lock().unwrap() = Some((held, release, waiter));
                        // A fan-out that waits for its helper's permit never returns by itself:
                        // give the budget back after a while, so that failure is an assert.
                        let (pressure, released) = (pressure.clone(), released.clone());
                        *watchdog.lock().unwrap() = Some(std::thread::spawn(move || {
                            let began = std::time::Instant::now();
                            while !released.load(Ordering::SeqCst) && began.elapsed() < std::time::Duration::from_secs(3) {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                            if !released.swap(true, Ordering::SeqCst) {
                                drop(pressure.lock().unwrap().take());
                            }
                        }));
                        pressure_ready.store(true, Ordering::Release);
                        // The helper leaves its item under that pressure, before the caller is
                        // done: what is left for it is its checkpoint (the settle covers the
                        // few instructions between its item's end and the pool's own count).
                        wait_for("the helper to finish its item", || helper_done.load(Ordering::Acquire));
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    } else {
                        helper_in_item.store(true, Ordering::Release);
                        // It keeps its permit through the item: giving it up here would make
                        // the item itself wait for the full budget.
                        wait_for("the budget to fill", || pressure_ready.load(Ordering::Acquire));
                        helper_done.store(true, Ordering::Release);
                    }
                });
                // Here the helper is out of its item, at its checkpoint or past it.
                let returned_before_release = !released.swap(true, Ordering::SeqCst);
                watchdog.into_inner().unwrap().expect("the caller ran an item").join().unwrap();
                // Dropping the sender releases the waiter's permit; the tokens go with it.
                if let Some((held, release, waiter)) = pressure.lock().unwrap().take() {
                    drop(held);
                    drop(release);
                    waiter.join().unwrap();
                }
                (ran.into_inner(), returned_before_release)
            })
            .unwrap();
        let (ran, returned_before_release) = worker_join(job).unwrap();
        assert_eq!(ran, 2, "both indices ran");
        assert!(returned_before_release, "the fan-out returned while the budget was still full");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// The caller that waits for a helper inside its last item lends its token meanwhile and
    /// takes it back when the item ends: it is not admitted anew. With the budget full (a higher
    /// class took the token the caller lent to wait) the fan-out still returns at once.
    #[test]
    fn a_fan_out_caller_takes_its_own_token_back_instead_of_a_new_admission() {
        in_own_budget!(a_fan_out_caller_takes_its_own_token_back_instead_of_a_new_admission);
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool_on(2, process_test_budget());
        let child_pool = pool.clone();
        let job = pool
            .submit(Class::Background, move || {
                let caller = std::thread::current().id();
                let helper_in_item = AtomicBool::new(false);
                let caller_item_done = AtomicBool::new(false);
                let released = Arc::new(AtomicBool::new(false));
                let pressure = Arc::new(Mutex::new(None));
                let watchdog = Mutex::new(None);
                child_pool.fan_out(2, |_| {
                    if std::thread::current().id() == caller {
                        wait_for("the helper to take the other item", || helper_in_item.load(Ordering::Acquire));
                        // Every other permit is held and a higher class waits for one: it
                        // takes the token the caller lends when it sleeps for the helper.
                        let budget = child_pool.budget();
                        let held = HeldTokens::new(budget, (budget.cores() as usize).saturating_sub(2), "fan-out occupant");
                        let (release, wait_release) = mpsc::channel::<()>();
                        let waiter_budget = budget.clone();
                        let waiter = std::thread::spawn(move || {
                            let permit = waiter_budget.admit(makepad_cpu_budget::VISIBLE, makepad_cpu_budget::APP, "fan-out waiter");
                            let _ = wait_release.recv();
                            waiter_budget.release(permit);
                        });
                        let permit = JOB.with(|j| j.borrow().as_ref().unwrap().permit.unwrap());
                        wait_for("a higher class waiting for a permit", || budget.should_yield(permit));
                        *pressure.lock().unwrap() = Some((held, release, waiter));
                        let (pressure, released) = (pressure.clone(), released.clone());
                        *watchdog.lock().unwrap() = Some(std::thread::spawn(move || {
                            let began = std::time::Instant::now();
                            while !released.load(Ordering::SeqCst) && began.elapsed() < std::time::Duration::from_secs(3) {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                            if !released.swap(true, Ordering::SeqCst) {
                                drop(pressure.lock().unwrap().take());
                            }
                        }));
                        caller_item_done.store(true, Ordering::Release);
                    } else {
                        helper_in_item.store(true, Ordering::Release);
                        // Stay in the item, permit held, until the caller sleeps for it (the
                        // settle covers the caller's way from its item into that sleep).
                        wait_for("the caller to finish its item", || caller_item_done.load(Ordering::Acquire));
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                });
                let returned_before_release = !released.swap(true, Ordering::SeqCst);
                let has_permit = JOB.with(|j| j.borrow().as_ref().unwrap().permit.is_some());
                // Its permit is a row of its own thread: asleep, the caller gives its token back.
                // A permit handed over by a helper stayed the helper's thread's, whose sleeps
                // lent the token the caller ran on; a checkpoint that yielded it counted it again.
                let lends_its_own = makepad_cpu_budget::lend();
                if lends_its_own {
                    makepad_cpu_budget::take_back();
                }
                watchdog.into_inner().unwrap().expect("the caller ran an item").join().unwrap();
                if let Some((held, release, waiter)) = pressure.lock().unwrap().take() {
                    drop(held);
                    drop(release);
                    waiter.join().unwrap();
                }
                (returned_before_release, has_permit, lends_its_own)
            })
            .unwrap();
        let (returned_before_release, has_permit, lends_its_own) = worker_join(job).unwrap();
        assert!(returned_before_release, "the caller came back while the budget was still full, without a new admission");
        assert!(has_permit, "the caller's job holds a permit again");
        assert!(lends_its_own, "the caller's permit is its own thread's: asleep, it lends its token");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn fan_out_finishes_when_all_helpers_yield_to_visible_work() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let helpers = 2;
        let pool = test_pool(helpers + 1);
        let child_pool = pool.clone();
        let job = pool
            .submit(Class::Background, move || {
                let caller = std::thread::current().id();
                let arrived = AtomicUsize::new(0);
                let caller_started = AtomicBool::new(false);
                let pressure_ready = AtomicBool::new(false);
                let seen = Mutex::new(Vec::new());
                let barrier = std::sync::Barrier::new(helpers + 1);
                child_pool.fan_out(256, |i| {
                    seen.lock().unwrap().push(i);
                    if std::thread::current().id() == caller
                        && !caller_started.swap(true, Ordering::Relaxed)
                    {
                        barrier.wait();
                        let budget = child_pool.budget();
                        let held = HeldTokens::new(budget, (budget.cores() as usize).saturating_sub(helpers + 1), "batch occupant");
                        let (release, released) = mpsc::channel();
                        let waiter_budget = budget.clone();
                        let waiter = std::thread::spawn(move || {
                            let permit = waiter_budget.admit(makepad_cpu_budget::VISIBLE, makepad_cpu_budget::APP, "batch waiter");
                            let _ = released.recv();
                            waiter_budget.release(permit);
                        });
                        let permit = JOB.with(|j| j.borrow().as_ref().unwrap().permit.unwrap());
                        wait_for("higher class waiting for the batch", || budget.should_yield(permit));
                        pressure_ready.store(true, Ordering::Release);
                        // Keep the caller in its first item so both helpers must
                        // relinquish their permits before the caller checkpoints.
                        wait_for("all batch helpers to leave", || {
                            child_pool
                                .inner
                                .state
                                .lock()
                                .unwrap()
                                .running
                                .iter()
                                .flatten()
                                .count()
                                == 1
                        });
                        drop(held);
                        release.send(()).unwrap();
                        waiter.join().unwrap();
                    } else if std::thread::current().id() != caller
                        && arrived.fetch_add(1, Ordering::SeqCst) < helpers
                    {
                        barrier.wait();
                        wait_for("the pressure on the batch", || pressure_ready.load(Ordering::Acquire));
                    }
                });
                // The contract: every index ran exactly once and the caller returned (here). The
                // helpers that left come back once the pressure is gone (the helper chain
                // re-enqueues itself: the fan-out widens again), so how many items they ran
                // besides their first is timing, not part of it.
                let mut seen = seen.into_inner().unwrap();
                seen.sort_unstable();
                assert_eq!(seen, (0..256).collect::<Vec<_>>());
            })
            .unwrap();
        worker_join(job).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn admission_waiters_leave_a_worker_for_higher_classes() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(3);
        let held = HeldTokens::new(pool.budget(), pool.budget().cores() as usize, "admission gate");
        let (began, started) = mpsc::channel();
        let bg = pool.submit(Class::Background, || ()).unwrap();
        wait_for("Background admission waiter", || {
            pool.inner.state.lock().unwrap().waiting[2]
        });
        let visible = pool.submit(Class::Visible, || ()).unwrap();
        wait_for("Visible admission waiter", || {
            pool.inner.state.lock().unwrap().waiting[1]
        });
        let interactive = pool
            .submit(Class::Interactive, move || began.send(()).unwrap())
            .unwrap();
        wait_for("Interactive admission waiter", || {
            pool.inner.state.lock().unwrap().waiting[0]
        });
        held.give_back_one();
        started.recv_timeout(NOTHING_MOVES).unwrap();
        worker_join(interactive).unwrap();
        drop(held);
        worker_join(visible).unwrap();
        worker_join(bg).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// The pool's one free worker waits for a Background permit when Visible work queues: it asks
    /// for a Visible permit instead and runs the Visible job while Background work has no permit,
    /// then waits for the Background job's own.
    #[test]
    fn a_background_admission_gives_way_to_visible_work_queued_behind_it() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        // Every permit Background work may have, held: Visible work still has room.
        let held = HeldTokens::new(pool.budget(), pool.budget().background_limit() as usize, "background permits");
        let (bg_started, bg_began) = mpsc::channel();
        let bg = pool.submit(Class::Background, move || bg_started.send(()).unwrap()).unwrap();
        wait_for("the worker to wait for a Background permit", || {
            pool.inner.state.lock().unwrap().waiting[2]
        });
        let (visible_started, visible_began) = mpsc::channel();
        let visible = pool.submit(Class::Visible, move || visible_started.send(()).unwrap()).unwrap();
        visible_began
            .recv_timeout(NOTHING_MOVES)
            .expect("the Visible job runs while the Background job has no permit");
        worker_join(visible).unwrap();
        assert!(bg_began.try_recv().is_err(), "the Background job waits for its own permit");
        wait_for("the worker to wait for a Background permit again", || {
            pool.inner.state.lock().unwrap().waiting[2]
        });
        drop(held);
        bg_began.recv_timeout(NOTHING_MOVES).unwrap();
        worker_join(bg).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn scope_wait_releases_its_permit_for_work_that_unblocks_a_child() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(3);
        // Two permits let the caller and its child start together.
        let held = HeldTokens::new(pool.budget(), pool.budget().cores() as usize - 2, "scope gate");
        let child_pool = pool.clone();
        let job = pool
            .submit(Class::Interactive, move || {
                let (started, began) = mpsc::channel();
                let (go, wait) = mpsc::channel();
                let value = AtomicUsize::new(0);
                child_pool.scope(|s| {
                    let value = &value;
                    s.spawn(move || {
                        started.send(()).unwrap();
                        wait.recv().unwrap();
                        value.store(42, Ordering::Release);
                    });
                    began.recv().unwrap();
                    child_pool
                        .submit(Class::Interactive, move || go.send(()).unwrap())
                        .unwrap()
                        .detach();
                });
                assert_eq!(value.load(Ordering::Acquire), 42);
            })
            .unwrap();
        worker_join(job).unwrap();
        drop(held);
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn scoped_cancellation_drops_borrowed_captures_before_returning() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        let child_pool = pool.clone();
        let job = pool
            .submit(Class::Visible, move || {
                struct Borrowed<'a>(&'a AtomicUsize);
                impl Drop for Borrowed<'_> {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let dropped = AtomicUsize::new(0);
                child_pool.scope(|s| {
                    let borrowed = Borrowed(&dropped);
                    s.spawn(move || {
                        drop(borrowed);
                        panic!("cancelled child ran");
                    })
                    .cancel();
                });
                assert_eq!(dropped.load(Ordering::Relaxed), 1);
                child_pool.scope(|s| {
                    assert!(matches!(
                        s.spawn(|| panic!("joined panic")).join(),
                        Err(TaskError::Panicked(_))
                    ));
                });
            })
            .unwrap();
        worker_join(job).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// A wait as the CPU budget's report writes it (`human`), in seconds.
    fn report_seconds(text: &str) -> f64 {
        let (number, unit) = text.trim().split_once(' ').expect("a number and a unit");
        let number: f64 = number.parse().expect("a number");
        number
            * match unit {
                "ns" => 1e-9,
                "us" => 1e-6,
                "ms" => 1e-3,
                "s" => 1.0,
                other => panic!("unit {other}"),
            }
    }

    #[test]
    fn a_strand_jobs_wait_behind_an_earlier_job_is_reported_as_the_strands() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let strand = Strand::new(&pool, "behind its strand");
        let (started, began) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let first = strand.submit(Class::Visible, Ticket::none(), move |_| {
            started.send(()).unwrap();
            wait.recv().unwrap();
        });
        began.recv().unwrap();
        let second = strand.submit(Class::Visible, Ticket::none(), |_| ());
        // the second job's wait behind the first, however long the box takes: long enough to tell
        // from a worker picking a job up
        let held = std::time::Instant::now();
        wait_for("the second job's wait", || held.elapsed() >= Duration::from_millis(2));
        let waited = held.elapsed();
        go.send(()).unwrap();
        worker_join(first).unwrap();
        worker_join(second).unwrap();
        let report = pool.budget().report_string();
        let line = report
            .lines()
            .find_map(|l| l.strip_prefix("behind an earlier job on its strand: wait p50 / p95 / max  "))
            .unwrap_or_else(|| panic!("the report has no strand waits:\n{report}"));
        let max = line.split(" / ").nth(2).and_then(|m| m.split(',').next()).expect("a max");
        // `human` prints integer nanoseconds, or one decimal place in the larger unit.
        let rounding = match max.trim().split_once(' ').unwrap().1 {
            "ns" => 0.0,
            "us" => 0.05e-6,
            "ms" => 0.05e-3,
            "s" => 0.05,
            other => panic!("unit {other}"),
        };
        assert!(report_seconds(max) + rounding >= waited.as_secs_f64(), "the strand's longest wait is {max}, the job waited {waited:?} behind the first:\n{report}");
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_job_parked_at_a_checkpoint_goes_on_when_its_handle_raises_it() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let (started, began) = mpsc::channel();
        let (go, proceed) = mpsc::channel();
        let (ran, order) = mpsc::channel();
        let first = pool.submit_named(Class::Background, "raised while parked", move || {
            started.send(()).unwrap();
            proceed.recv().unwrap();
            checkpoint().unwrap();
            ran.send(("background job", current_class())).unwrap();
        }).unwrap();
        began.recv_timeout(NOTHING_MOVES).unwrap();
        let budget = pool.budget();
        let held = HeldTokens::new(budget, budget.cores() as usize - 1, "the rest of the machine");
        let mut person = budget.admission();
        let mut poll = || person.poll(makepad_cpu_budget::INTERACTIVE, makepad_cpu_budget::APP, "a person");
        assert!(poll().is_none(), "every token is held before the checkpoint");
        go.send(()).unwrap();
        let waiting = |class| budget.tokens().waiting.iter().any(|w| w.class == class);
        wait_for("the job to park at Background", || waiting(makepad_cpu_budget::BACKGROUND));
        let permit = poll().expect("the person's work takes the token yielded at the checkpoint");
        let person_permit = AtEnd(|| budget.release(permit));
        assert_eq!(order.try_recv(), Err(mpsc::TryRecvError::Empty), "the job is still parked at Background");
        first.raise(Class::Interactive);
        let waiters = budget.tokens().waiting;
        assert_eq!(order.try_recv(), Err(mpsc::TryRecvError::Empty), "the raised job still needs a token");
        assert!(waiters.iter().any(|w| w.class == makepad_cpu_budget::INTERACTIVE)
            && !waiters.iter().any(|w| w.class == makepad_cpu_budget::BACKGROUND),
            "the parked job must already be waiting at Interactive when raise returns");
        held.give_back_one();
        assert_eq!(order.recv_timeout(NOTHING_MOVES), Ok(("background job", Some(Class::Interactive))));
        drop(person_permit);
        drop(held);
        worker_join(first).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_job_on_its_way_takes_the_class_its_handle_raises_it_to() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let budget = pool.budget().clone();
        let (started, began) = mpsc::channel();
        let (go, proceed) = mpsc::channel();
        let (ran, observed) = mpsc::channel();
        let job = pool.submit_named(Class::Background, "raised while running", move || {
            started.send(current_class()).unwrap();
            for _ in 0..2 {
                proceed.recv().unwrap();
                checkpoint().unwrap();
                let row = budget.tokens().holders.iter().find(|h| h.label == "raised while running").map(|h| h.class);
                ran.send((current_class(), row)).unwrap();
            }
        }).unwrap();
        assert_eq!(began.recv_timeout(NOTHING_MOVES), Ok(Some(Class::Background)));
        let control = job.class().expect("a submitted job has a class control");
        for class in [Class::Visible, Class::Background] {
            control.raise(class);
            go.send(()).unwrap();
            assert_eq!(observed.recv_timeout(NOTHING_MOVES), Ok((Some(Class::Visible), Some(makepad_cpu_budget::VISIBLE))),
                "after requesting {class:?}, the job and its permit must both be Visible");
        }
        worker_join(job).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_queued_job_its_handle_raises_starts_ahead_of_its_old_class() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(1);
        let (started, began) = mpsc::channel();
        let (open, gate) = mpsc::channel::<()>();
        let blocker = pool.submit(Class::Interactive, move || {
            started.send(()).unwrap();
            let _ = gate.recv();
        }).unwrap();
        began.recv_timeout(NOTHING_MOVES).unwrap();
        let (ran, order) = mpsc::channel();
        let first_ran = ran.clone();
        let a = pool.submit(Class::Background, move || first_ran.send(("A", current_class())).unwrap()).unwrap();
        let b = pool.submit(Class::Visible, move || ran.send(("B", current_class())).unwrap()).unwrap();
        a.raise(Class::Interactive);
        assert_eq!(pool.inner.queued[makepad_cpu_budget::BACKGROUND as usize].load(Ordering::Relaxed), 0,
            "the raise moves A out of the Background queue before a worker is free");
        drop(open);
        assert_eq!(order.recv_timeout(NOTHING_MOVES), Ok(("A", Some(Class::Interactive))));
        assert_eq!(order.recv_timeout(NOTHING_MOVES), Ok(("B", Some(Class::Visible))));
        worker_join(blocker).unwrap();
        worker_join(a).unwrap();
        worker_join(b).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn a_strand_job_runs_at_the_class_of_a_more_urgent_job_queued_behind_it() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        // Background's share is taken: a background job waits for a token, a visible one has room.
        let pool = test_pool(2);
        let held = HeldTokens::new(pool.budget(), pool.budget().background_limit() as usize, "background share");
        let strand = Strand::new(&pool, "raised");
        let (ran, order) = mpsc::channel();
        let first_ran = ran.clone();
        let first = strand.submit(Class::Background, Ticket::none(), move |_| first_ran.send("background").unwrap());
        wait_for("the background job to wait for a token", || pool.inner.state.lock().unwrap().waiting[2]);
        let second = strand.submit(Class::Visible, Ticket::none(), move |_| ran.send("visible").unwrap());
        assert_eq!(order.recv_timeout(NOTHING_MOVES), Ok("background"), "the background job ahead of a visible one runs at its class");
        assert_eq!(order.recv_timeout(NOTHING_MOVES), Ok("visible"));
        worker_join(first).unwrap();
        worker_join(second).unwrap();
        drop(held);
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// The job a raised wrapper runs keeps that class: it ran at its own from its first line, and
    /// parked at its first checkpoint for its own class's share.
    #[test]
    fn a_strand_job_admitted_for_a_more_urgent_one_behind_it_runs_at_that_class() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let held = HeldTokens::new(pool.budget(), pool.budget().background_limit() as usize, "background share");
        let strand = Strand::new(&pool, "raised");
        let (ran, order) = mpsc::channel();
        let first = strand.submit(Class::Background, Ticket::none(), move |_| ran.send(current_class()).unwrap());
        wait_for("the background job to wait for a token", || pool.inner.state.lock().unwrap().waiting[2]);
        let second = strand.submit(Class::Visible, Ticket::none(), |_| ());
        assert_eq!(order.recv_timeout(NOTHING_MOVES), Ok(Some(Class::Visible)));
        worker_join(first).unwrap();
        worker_join(second).unwrap();
        drop(held);
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// Why (user): a plate load showed "waiting for a free worker thread" with most cores busy,
    /// behind a background job on the model's strand that had parked at a checkpoint: only
    /// Background's share would let it go on, however urgent what waited behind it.
    #[test]
    fn a_strand_job_parked_at_a_checkpoint_goes_on_for_a_more_urgent_one_behind_it() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let strand = Strand::new(&pool, "raised while parked");
        let (started, began) = mpsc::channel();
        let (go, proceed) = mpsc::channel();
        let (ran, order) = mpsc::channel();
        let first_ran = ran.clone();
        let first = strand.submit(Class::Background, Ticket::none(), move |_| {
            started.send(()).unwrap();
            proceed.recv().unwrap();
            let _ = checkpoint();
            first_ran.send(("background job", current_class())).unwrap();
        });
        began.recv().unwrap();
        // Only the job's checkpoint can free a token for the person's work on this budget.
        let budget = pool.budget();
        let held = HeldTokens::new(budget, budget.cores() as usize - 1, "the rest of the machine");
        let (end, person_end) = mpsc::channel::<()>();
        let person_in = Arc::new(AtomicBool::new(false));
        let admitted = person_in.clone();
        let person_budget = budget.clone();
        let person = std::thread::spawn(move || {
            let permit = person_budget.admit(makepad_cpu_budget::INTERACTIVE, makepad_cpu_budget::APP, "a person");
            admitted.store(true, Ordering::Release);
            let _ = person_end.recv();
            person_budget.release(permit);
        });
        let waiting = |class| budget.tokens().waiting.iter().any(|w| w.class == class);
        wait_for("the person's work to wait", || {
            assert!(!person_in.load(Ordering::Acquire), "the person's work came in with every token taken");
            waiting(makepad_cpu_budget::INTERACTIVE)
        });
        go.send(()).unwrap();
        wait_for("the job to park for Background's share and the person to take its token", || {
            assert!(order.try_recv().is_err(), "the job ran on at its checkpoint with a person's work waiting");
            waiting(makepad_cpu_budget::BACKGROUND) && person_in.load(Ordering::Acquire)
        });
        let second = strand.submit(Class::Interactive, Ticket::none(), move |_| ran.send(("load", current_class())).unwrap());
        wait_for("the parked job to wait at Interactive", || {
            assert!(order.try_recv().is_err(), "the raised job ran before a token was free");
            waiting(makepad_cpu_budget::INTERACTIVE)
        });
        // One token comes free that only Interactive may take.
        held.give_back_one();
        assert_eq!(order.recv_timeout(NOTHING_MOVES), Ok(("background job", Some(Class::Interactive))), "the parked job must resume at Interactive");
        assert_eq!(order.recv_timeout(NOTHING_MOVES), Ok(("load", Some(Class::Interactive))));
        drop(end);
        person.join().unwrap();
        drop(held);
        worker_join(first).unwrap();
        worker_join(second).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    /// A job that has started and runs on takes the class at its next checkpoint: it holds its token
    /// through whatever a higher class leaves behind it.
    #[test]
    fn a_strand_job_on_its_way_takes_the_class_of_a_more_urgent_one_behind_it() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let strand = Strand::new(&pool, "raised while it runs");
        let (started, began) = mpsc::channel();
        let budget = pool.budget().clone();
        let go = Arc::new(AtomicBool::new(false));
        let (ran, order) = mpsc::channel();
        let first_go = go.clone();
        let first = strand.submit(Class::Background, Ticket::none(), move |_| {
            started.send(current_class()).unwrap();
            wait_for("the test's go", || first_go.load(Ordering::Acquire));
            let _ = checkpoint();
            ran.send((current_class(), budget.tokens().holders.iter().any(|h| h.label == "raised while it runs" && h.class == makepad_cpu_budget::VISIBLE))).unwrap();
        });
        assert_eq!(began.recv().unwrap(), Some(Class::Background));
        let second = strand.submit(Class::Visible, Ticket::none(), |_| ());
        go.store(true, Ordering::Release);
        assert_eq!(order.recv_timeout(NOTHING_MOVES), Ok((Some(Class::Visible), true)));
        worker_join(first).unwrap();
        worker_join(second).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }

    #[test]
    fn draining_a_strand_runs_accepted_successors_and_refuses_new_submits() {
        let _serial = POOL_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let pool = test_pool(2);
        let strand = Strand::new(&pool, "draining");
        let (started, began) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let first = strand.submit(Class::Visible, Ticket::none(), move |_| {
            started.send(()).unwrap();
            wait.recv().unwrap();
        });
        began.recv().unwrap();
        let next = strand.submit(Class::Interactive, Ticket::none(), |_| 42);
        let shutdown = pool.shutdown(ShutdownMode::Drain);
        let late = strand.submit(Class::Interactive, Ticket::none(), |_| {
            panic!("late strand job ran")
        });
        assert_eq!(worker_join(late), Err(TaskError::Cancelled));
        go.send(()).unwrap();
        worker_join(first).unwrap();
        assert_eq!(worker_join(next).unwrap(), 42);
        worker_join(shutdown).unwrap();
        worker_join(pool.shutdown_pool(ShutdownMode::Drain)).unwrap();
    }
