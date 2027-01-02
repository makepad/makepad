use super::*;
use super::super::event::{admit, app_crate, set_app_scope};
use std::sync::Barrier;
use std::time::Duration;

const SOURCE: &str = "#[lang = \"sized\"] trait Sized {} #[lang = \"copy\"] trait Copy {} impl Copy for i32 {} impl Copy for bool {} fn a(x: &mut i32) { let p = &mut *x; let q = &mut *x; *p = 1; *q = 2; }\nfn b(x: &mut i32) { let p = &mut *x; let q = &mut *x; *p = 1; *q = 2; }\nfn c(x: &mut i32) { let p = &mut *x; let q = &mut *x; *p = 1; *q = 2; }\nfn clean() {}\nfn bad(x: &mut i32) { let p = &*x; let q = &mut *x; let z = *p; *q = z; }\nfn typefail() { let n: i32 = false; }\n";

// The worker and event bus are process-wide, as in the compiler's settle harness.
fn child(name: &str) -> bool {
    if std::env::var_os("GANDALF_TEST_CHILD").is_some() { return false; }
    let status = crate::test_child::status(std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("borrowck::lazy::lazy_tests::{name}"), "--test-threads=1"])
        .env("GANDALF_TEST_CHILD", "1"));
    assert!(status.success()); true
}
fn fixture(dir: &str, source: &str) -> (Program, Tcx) {
    let session = Arc::new(crate::Session::default());
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gandalf_fixture").join(dir);
    let root = directory.join(format!("input-{}.rs", std::process::id())).display().to_string();
    std::fs::write(&root, source).unwrap();
    let mut prog = Program::new(&session);
    prog.load_crate("fixture", &root, 2021, crate::cfg::CfgSet::host(&session, &[]), Vec::new()).unwrap();
    std::fs::remove_file(&root).unwrap();
    prog.resolve_imports();
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    set_app_scope(vec![app_root()]);
    (prog, tcx)
}
/// The app fixture crate's root source path: the one crate the tests' scope admits.
fn app_root() -> String {
    format!("{}/tests/gandalf_fixture/app/input-{}.rs", env!("CARGO_MANIFEST_DIR"), std::process::id())
}
fn named(prog: &Program, name: &str) -> DefId {
    (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|d| prog.name(*d) == name).unwrap()
}
struct TestFront {
    prog: Program, tcx: Tcx, quiet: AtomicU64, calls: AtomicU64,
    block_call: u64, entered: Barrier, release: Barrier,
    /// the next stored-verdict lookup panics (under the worker, outside the body's own check)
    panic_stored: AtomicBool,
    /// the front acquisition (1-based) during which a front-end writer waits (0: none)
    writer_call: AtomicU64,
    /// the front end's lock: checks read under it, a live patch writes (lazy::carry_epoch)
    lock: std::sync::RwLock<()>,
}
impl TestFront {
    fn new(block_call: u64) -> Arc<Self> { Self::of(SOURCE, block_call) }
    fn of(source: &str, block_call: u64) -> Arc<Self> {
        let (prog, tcx) = fixture("app", source);
        Arc::new(Self { prog, tcx, quiet: AtomicU64::new(0), calls: AtomicU64::new(0), block_call,
            entered: Barrier::new(2), release: Barrier::new(2), panic_stored: AtomicBool::new(false), writer_call: AtomicU64::new(0),
            lock: std::sync::RwLock::new(()) })
    }
    /// A live patch: the next collect epoch, each owner carried as `owner` says, under the front
    /// end's write lock as the driver does it (no check runs meanwhile, none sees the new epoch early).
    fn patch(&self, owner: &dyn Fn(DefId) -> Carry) {
        let _w = self.lock.write().unwrap();
        let from = self.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst);
        carry_epoch(self.identity(), from, from + 1, owner);
    }
    fn epoch(&self) -> u64 { self.tcx.collect_epoch.load(Ordering::SeqCst) }
    fn enqueue(self: &Arc<Self>, name: &str, cached_clean: bool) -> DefId {
        let def = named(&self.prog, name);
        let src: Arc<dyn FrontSource> = self.clone();
        note_compiled(&self.prog.session.options, &src, NoteFn { def, args: Vec::new(), cache_key: None, epoch: self.epoch(), rank: None, cached: cached_clean.then_some(StoredVerdict::Clean) });
        def
    }
    fn ungate(&self) { self.quiet.store(u64::MAX, Ordering::SeqCst); WAKE.notify_all(); }
}
impl FrontSource for TestFront {
    fn with_front(&self, f: &mut dyn FnMut(&Program, &Tcx, &crate::tcx::EvalCx<'_>)) -> bool {
        let _r = self.lock.read().unwrap();
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == self.block_call { self.entered.wait(); self.release.wait(); }
        let _writer = (call == self.writer_call.load(Ordering::SeqCst)).then(crate::preempt::WriterWaiting::new);
        let state = crate::tcx::EvalState::new();
        f(&self.prog, &self.tcx, &crate::tcx::EvalCx::new(&self.prog, &self.tcx, crate::tcx::TypingEnv::fully_monomorphized(&self.prog), &state));
        true
    }
    fn quiet_ns(&self) -> u64 { self.quiet.load(Ordering::SeqCst) }
    fn lower_priority(&self) {}
    fn identity(&self) -> usize { self as *const Self as usize }
    fn owner_verdict(&self, _prog: &Program, _def: DefId, _epoch: u64) -> (Option<u128>, Option<StoredVerdict>) {
        if self.panic_stored.swap(false, Ordering::SeqCst) { panic!("stored verdict lookup panic"); }
        (None, None)
    }
}
// The waits below have no wall-clock limit: the worker's progress depends on the machine (a
// JIT-run test binary compiles the checker on first use, and a loaded machine runs it slower);
// a worker that never delivers hangs the test, which the harness reports.
fn event(rx: &Receiver<GandalfEvent>) -> GandalfEvent { rx.recv().expect("per-function event") }
fn wait_verdict(f: &TestFront, def: DefId) -> FnVerdict {
    loop {
        let v = verdict(f.identity(), def, &[], f.epoch());
        if v != FnVerdict::Pending { return v; }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The checks the worker has counted, once they are `n` or more: a verdict shows before its check
/// is counted.
fn wait_checked(n: u64) -> u64 {
    loop {
        let checked = CHECKED.load(Ordering::SeqCst);
        if checked >= n { return checked; }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn events_arrive_per_fn_before_queue_drains() {
    if child("events_arrive_per_fn_before_queue_drains") { return; }
    let front = TestFront::new(4);
    let (id, rx) = subscribe();
    for name in ["a", "b", "c", "clean"] { front.enqueue(name, false); }
    front.ungate();
    for (i, name) in ["a", "b", "c"].iter().enumerate() {
        let ev = event(&rx);
        let def = named(&front.prog, name);
        assert_eq!(ev.error.fn_path, front.prog.def_path(def));
        assert_eq!(ev.error.file, front.prog.file_paths[front.prog.def(def).file as usize]);
        assert_eq!((ev.error.line, ev.error.col, ev.error.code), (i as u32 + 1, if i == 0 { 153 } else { 46 }, "E0499"));
        assert_eq!(ev.origin, Origin::Background);
    }
    front.entered.wait();
    assert_eq!(verdict(front.identity(), named(&front.prog, "clean"), &[], front.epoch()), FnVerdict::Pending);
    front.release.wait();
    assert_eq!(wait_verdict(&front, named(&front.prog, "clean")), FnVerdict::Clean);
    unsubscribe(id); assert!(rx.recv().is_err()); stop();
}

#[test]
fn priority_order_respected() {
    if child("priority_order_respected") { return; }
    let front = TestFront::new(0);
    let (id, rx) = subscribe();
    let a = front.enqueue("a", false); let b = front.enqueue("b", false); let c = front.enqueue("c", false);
    let epoch = front.epoch();
    let stale = STALE.load(Ordering::Relaxed);
    set_ranks(front.identity(), epoch + 1, &[(c, vec![], 0), (a, vec![], 5)]);
    assert_eq!(STALE.load(Ordering::Relaxed) - stale, 3);
    for def in [a, b, c] { assert_eq!(verdict(front.identity(), def, &[], epoch), FnVerdict::Unchecked("stale".into())); }
    set_ranks(front.identity(), epoch, &[(b, vec![], 0)]);
    front.tcx.collect_epoch.store(epoch + 1, Ordering::SeqCst);
    for name in ["a", "b", "c"] { front.enqueue(name, false); }
    set_ranks(front.identity(), epoch + 1, &[(a, vec![], 5)]);
    front.ungate();
    let events = [event(&rx), event(&rx), event(&rx)];
    assert_eq!(events.each_ref().map(|e| e.error.owner), [c, a, b]);
    assert!(events.windows(2).all(|p| p[0].seq < p[1].seq));
    unsubscribe(id); stop();
}

#[test]
fn a_live_edits_check_goes_ahead_of_hot_code() {
    if child("a_live_edits_check_goes_ahead_of_hot_code") { return; }
    let front = TestFront::new(0);
    let (id, rx) = subscribe();
    // the startup queued a and b; the edit's c comes next, and hot code then promotes a and b
    let a = front.enqueue("a", false); let b = front.enqueue("b", false);
    let c = named(&front.prog, "c");
    let src: Arc<dyn FrontSource> = front.clone();
    note_compiled(&front.prog.session.options, &src, NoteFn { def: c, args: Vec::new(), cache_key: None, epoch: front.epoch(), rank: Some(RANK_EDIT), cached: None });
    set_ranks(front.identity(), front.epoch(), &[(a, vec![], RANK_HOT), (b, vec![], RANK_HOT)]);
    front.ungate();
    let events = [event(&rx), event(&rx), event(&rx)];
    assert_eq!(events.each_ref().map(|e| e.error.owner), [c, a, b]);
    unsubscribe(id); stop();
}

/// After a start, a body no earlier run checked clean (RANK_EDITED: the one just edited) is
/// checked while compiles go on, ahead of hot code's checks; the startup's other checks wait
/// for the compiles to go quiet (an edited per-frame body's error came 228 s after its app's
/// start, behind them, W14431, 11-19).
#[test]
fn an_edited_bodys_check_goes_ahead_of_the_startups_while_compiles_go_on() {
    if child("an_edited_bodys_check_goes_ahead_of_the_startups_while_compiles_go_on") { return; }
    let front = TestFront::new(0);
    let (id, rx) = subscribe();
    // the startup queued a, b and c; the edited bad compiles after them, and hot code promotes b
    let (a, b) = (front.enqueue("a", false), front.enqueue("b", false));
    front.enqueue("c", false);
    let bad = named(&front.prog, "bad");
    let src: Arc<dyn FrontSource> = front.clone();
    note_compiled(&front.prog.session.options, &src, NoteFn { def: bad, args: Vec::new(), cache_key: None, epoch: front.epoch(), rank: Some(RANK_EDITED), cached: None });
    set_ranks(front.identity(), front.epoch(), &[(b, vec![], RANK_HOT)]);
    // (compiles go on: the quiet gate stays shut)
    let events = [event(&rx), event(&rx)];
    assert_eq!(events.each_ref().map(|e| e.error.owner), [bad, b], "the edited body first, then hot code, while compiles go on");
    assert_eq!(verdict(front.identity(), a, &[], front.epoch()), FnVerdict::Pending, "the startup's other checks wait for quiet");
    front.ungate();
    assert_eq!(event(&rx).error.owner, a, "and run once it is quiet");
    unsubscribe(id); stop();
}

#[test]
fn gate_returns_app_errors() {
    if child("gate_returns_app_errors") { return; }
    let (prog, tcx) = fixture("app", SOURCE);
    let (id, rx) = subscribe(); let bad = named(&prog, "bad");
    let epoch = tcx.collect_epoch.load(Ordering::SeqCst);
    let g = check_now(&prog, &tcx, &CheckRequest { changed: &[bad], instances: &[], checked: &[], growth: None, origin: Origin::Gate, epoch, fv: None });
    assert!(g.refuses()); assert_eq!(g.events.len(), 1); assert_eq!(g.events[0].error.code, "E0502");
    assert_eq!(event(&rx), g.events[0]); assert_eq!(g.events[0].origin, Origin::Gate);
    let clean = named(&prog, "clean");
    let g = check_now(&prog, &tcx, &CheckRequest { changed: &[clean], instances: &[], checked: &[], growth: None, origin: Origin::Gate, epoch, fv: None });
    assert!(!g.refuses()); assert_eq!(verdict(0, clean, &[], epoch), FnVerdict::Clean);
    unsubscribe(id);
}

#[test]
fn guard_filters_non_app() {
    if child("guard_filters_non_app") { return; }
    assert!(!reject_trap_allowed());
    let (id, rx) = subscribe();
    for dir in ["framework", "vendor/dep"] {
        let (prog, tcx) = fixture(dir, SOURCE); let bad = named(&prog, "bad");
        let epoch = tcx.collect_epoch.load(Ordering::SeqCst);
        let g = check_now(&prog, &tcx, &CheckRequest { changed: &[bad], instances: &[], checked: &[], growth: None, origin: Origin::Gate, epoch, fv: None });
        assert!(!g.refuses()); assert_eq!(g.withheld, 1); assert!(rx.try_recv().is_err());
        assert!(matches!(verdict(0, bad, &[], epoch), FnVerdict::Errors(_)));
    }
    let (app, _) = fixture("app", SOURCE);
    assert!(app_crate(&app, 0));
    let (prog, _) = fixture("framework", SOURCE);
    assert!(!app_crate(&prog, 0));
    assert!(admit(&app, 0), "the two programs both have a crate zero");
    assert!(!admit(&prog, 0));
    // Membership is by the crate's root path: its directory or the project containing it
    // does not admit it; another spelling of the same root path does.
    let project = format!("{}/tests/gandalf_fixture", env!("CARGO_MANIFEST_DIR"));
    set_app_scope(vec![format!("{project}/framework"), project.clone()]);
    assert!(!app_crate(&prog, 0));
    set_app_scope(vec![format!("{project}/app/../framework/input-{}.rs", std::process::id())]);
    assert!(app_crate(&prog, 0));
    assert!(admit(&prog, 0), "changing scope invalidates a cached rejection");
    set_app_scope(Vec::new());
    assert!(!app_crate(&prog, 0));
    assert!(!admit(&prog, 0), "changing scope invalidates a cached admission");
    // The one all-crates switch applies on top of the compiled default. It is read once a run: a
    // change of the environment is seen after the run's end (reset_statics), as a fresh process
    // sees it.
    assert!(!admit(&prog, 0));
    std::env::set_var("RELAX_GANDALF_ALL", "1");
    assert!(!admit(&prog, 0), "the switch is read once a run");
    unsafe { super::super::event::reset_statics() };
    assert!(admit(&prog, 0));
    std::env::set_var("RELAX_GANDALF_ALL", "0");
    unsafe { super::super::event::reset_statics() };
    assert!(!admit(&prog, 0));
    std::env::remove_var("RELAX_GANDALF_ALL");
    unsubscribe(id);
}

/// A check reports the crates it was asked about, framework or not: a gate or background check
/// of the same crate keeps quiet (a borrow error in libs/ passed `makepad check` and `makepad test`).
#[test]
fn a_check_reports_a_non_app_crate() {
    if child("a_check_reports_a_non_app_crate") { return; }
    let (prog, tcx) = fixture("framework", SOURCE); let bad = named(&prog, "bad");
    assert!(!admit(&prog, 0));
    let epoch = tcx.collect_epoch.load(Ordering::SeqCst);
    let error = BorrowError { fn_path: "bad".into(), owner: bad, krate: 0, code: "E0597", message: String::new(), file: String::new(), line: 1, col: 1, end_line: 1, end_col: 1, labels: Vec::new(), notes: Vec::new(), helps: Vec::new(), fv_only: false };
    for (origin, reported) in [(Origin::Check, 1), (Origin::Serve, 1), (Origin::Gate, 0), (Origin::Background, 0)] {
        let events = report_checked(&prog, 0, epoch, bad, &[], vec![error.clone()], origin);
        assert_eq!(events.len(), reported, "{origin:?}");
    }
}

#[test]
fn cancelled_install_leaves_the_owner_check_runnable() {
    if child("cancelled_install_leaves_the_owner_check_runnable") { return; }
    let front = TestFront::new(0);
    let src: Arc<dyn FrontSource> = front.clone();
    let bad = front.enqueue("bad", false);
    let clean = named(&front.prog, "clean");
    let epoch = front.epoch();
    let check = |def| check_before_run(&front.prog, &front.tcx, &src, def, epoch, None, None);
    for def in [bad, clean] {
        let _opt_in = crate::preempt::Preemptible::on();
        let _writer = crate::preempt::WriterWaiting::new();
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(def)));
        assert!(stopped.is_err_and(|p| crate::preempt::is_preempted(&*p)));
    }
    assert_eq!(PANICS.load(Ordering::Relaxed), 0);
    assert_eq!(front.enqueue("clean", false), clean);
    for def in [bad, clean] {
        assert_eq!(verdict(front.identity(), def, &[], epoch), FnVerdict::Pending);
        assert!(queue_place(front.identity(), def, epoch).is_some());
    }
    assert_eq!(check(bad)[0].error.code, "E0502");
    assert!(check(clean).is_empty());
    assert_eq!(verdict(front.identity(), clean, &[], epoch), FnVerdict::Clean);
    assert_eq!(queued(), 0);
    stop();
}

#[test]
fn check_before_run_decides_before_the_background() {
    if child("check_before_run_decides_before_the_background") { return; }
    // the worker stays gated (never quiet): every verdict below comes from check_before_run
    let front = TestFront::new(0);
    let src: Arc<dyn FrontSource> = front.clone();
    let (id, rx) = subscribe();
    let bad = front.enqueue("bad", false);
    assert_eq!(verdict(front.identity(), bad, &[], front.epoch()), FnVerdict::Pending);
    let refused = check_before_run(&front.prog, &front.tcx, &src, bad, front.epoch(), None, None);
    assert_eq!(refused.len(), 1); assert_eq!(refused[0].error.code, "E0502"); assert_eq!(refused[0].origin, Origin::Run);
    assert_eq!(event(&rx), refused[0]);
    assert!(matches!(verdict(front.identity(), bad, &[], front.epoch()), FnVerdict::Errors(_)));
    // asked again (another instance of the same owner): the recorded errors, no second check
    assert_eq!(check_before_run(&front.prog, &front.tcx, &src, bad, front.epoch(), None, None), refused);
    assert!(rx.try_recv().is_err());
    let clean = named(&front.prog, "clean");
    assert!(check_before_run(&front.prog, &front.tcx, &src, clean, front.epoch(), None, None).is_empty());
    assert_eq!(verdict(front.identity(), clean, &[], front.epoch()), FnVerdict::Clean);
    // asked again, its verdict answers without the queue, which the background may be holding
    std::thread::scope(|s| {
        let held = QUEUE.lock().unwrap();
        let (tx, answered) = std::sync::mpsc::channel();
        let (front, src) = (&front, &src);
        s.spawn(move || tx.send(check_before_run(&front.prog, &front.tcx, src, clean, front.epoch(), None, None)));
        let answer = answered.recv_timeout(Duration::from_secs(20));
        drop(held);
        assert_eq!(answer.expect("the verdict waits for the queue"), []);
    });
    // a body the checker cannot certify (type errors) runs: rustc's verdict on it is typeck's
    let fail = named(&front.prog, "typefail");
    assert!(check_before_run(&front.prog, &front.tcx, &src, fail, front.epoch(), None, None).is_empty());
    // a stored clean verdict is trusted without a check
    let a = named(&front.prog, "a");
    assert!(check_before_run(&front.prog, &front.tcx, &src, a, front.epoch(), None, Some(StoredVerdict::Clean)).is_empty());
    assert_eq!(verdict(front.identity(), a, &[], front.epoch()), FnVerdict::Clean);
    unsubscribe(id); stop();
}

/// A panic around the body's check stays in that item and is reported; the worker goes on (a
/// worker that ended left every later verdict pending for the rest of the run).
#[test]
fn a_panic_around_the_check_is_reported_and_the_worker_goes_on() {
    if child("a_panic_around_the_check_is_reported_and_the_worker_goes_on") { return; }
    let front = TestFront::new(0);
    front.panic_stored.store(true, Ordering::SeqCst);
    let first = front.enqueue("clean", false);
    front.ungate();
    assert_eq!(wait_verdict(&front, first), FnVerdict::Unchecked("checker failure: stored verdict lookup panic".into()));
    assert_eq!(PANICS.load(Ordering::Relaxed), 1);
    assert!(PANIC_NOTES.lock().unwrap()[0].contains("clean: stored verdict lookup panic"), "{:?}", PANIC_NOTES.lock().unwrap());
    let next = front.enqueue("a", false);
    assert!(matches!(wait_verdict(&front, next), FnVerdict::Errors(_)));
    stop();
}

#[test]
fn verdict_states() {
    if child("verdict_states") { return; }
    let front = TestFront::new(0);
    let clean = front.enqueue("clean", false); let bad = front.enqueue("a", false); let fail = front.enqueue("typefail", false);
    assert_eq!(verdict(front.identity(), clean, &[], front.epoch()), FnVerdict::Pending);
    let cached = front.enqueue("b", true);
    assert_eq!(verdict(front.identity(), cached, &[], front.epoch()), FnVerdict::Clean);
    front.ungate();
    assert_eq!(wait_verdict(&front, clean), FnVerdict::Clean);
    assert!(matches!(wait_verdict(&front, bad), FnVerdict::Errors(_)));
    assert_eq!(wait_verdict(&front, fail), FnVerdict::Unchecked("typeck".into())); stop();
}

#[test]
fn an_idle_worker_does_not_keep_its_source_alive() {
    if child("an_idle_worker_does_not_keep_its_source_alive") { return; }
    // the worker starts with the first enqueuer's source; once the queue is empty it waits
    // without it, so a settle rebuild's replaced front state (and what its memos hold) can go
    let front = TestFront::new(0);
    let clean = front.enqueue("clean", false);
    front.ungate();
    assert_eq!(wait_verdict(&front, clean), FnVerdict::Clean);
    let weak = Arc::downgrade(&front);
    drop(front);
    while weak.strong_count() > 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    stop();
}

#[test]
fn settle_rebuild_keeps_verdicts_and_queued_checks() {
    if child("settle_rebuild_keeps_verdicts_and_queued_checks") { return; }
    // the worker stays gated until the rebuild is done: `clean` is still queued across it
    let front = TestFront::new(0);
    let clean = front.enqueue("clean", false);
    let cached = front.enqueue("b", true);
    let queued_before = queued();
    // the settle rebuild: the same program at the next collect epoch, under the write lock
    {
        let _w = front.lock.write().unwrap();
        let from = front.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst);
        carry_whole(front.identity(), from, from + 1);
    }
    assert_eq!(verdict(front.identity(), cached, &[], front.epoch()), FnVerdict::Clean, "a verdict reached before the rebuild");
    assert_eq!(verdict(front.identity(), clean, &[], front.epoch()), FnVerdict::Pending, "a check queued before the rebuild");
    // noting the body again at the new epoch queues nothing new
    front.enqueue("clean", false);
    assert_eq!(queued(), queued_before);
    front.ungate();
    assert_eq!(wait_verdict(&front, clean), FnVerdict::Clean);
    stop();
}

#[test]
fn render_matches_old() {
    if child("render_matches_old") { return; }
    let (prog, _) = fixture("app", "fn clean() {}\n"); let def = named(&prog, "clean");
    let span = crate::mir::Span { file: prog.def(def).file, lo: 3, hi: 8 };
    let mut d = super::super::diagnostics::Diag::new("E0502", span, "cannot borrow `x`");
    d.span_label(span, "primary"); d.note("a note"); d.help("a help");
    let e = super::super::diagnostics::capture(&prog, def, &d);
    assert_eq!(e.render(), format!("error[E0502]: cannot borrow `x`\n  --> {}:1:4\n  |\n1 | fn clean() {{}}\n  |    ^^^^^ primary\n  |\n  = note: a note\n  = help: a help\n", e.file));
    let json = format!("{{\"severity\":\"error\",\"code\":\"E0502\",\"message\":\"cannot borrow `x`\",\"file\":{},\"line\":1,\"col\":4,\"end_line\":1,\"end_col\":9,\"phase\":\"borrowck\",\"notes\":[\"a note\",\"primary\"],\"suggestion\":{{\"message\":\"a help\",\"replacement\":null}},\"item\":{}}}", crate::diag::quote(&e.file), crate::diag::quote(&e.fn_path));
    assert_eq!(e.to_diagnostic().to_json(), json);
    assert_eq!(e.one_line(), format!("{}:1:4: error[E0502]: cannot borrow `x`", e.file));
    assert!(e.mentions("x")); assert!(!e.mentions("y"));
}

/// `SOURCE` and `n` more clean owners (`owner0`..): more than discovery queues per front read.
fn many_owners(n: usize) -> String {
    let mut source = SOURCE.to_string();
    for i in 0..n { source.push_str(&format!("fn owner{i}() {{}}\n")); }
    source
}
/// The owners discovery has queued so far.
fn discovered(front: &TestFront) -> usize {
    QUEUE.lock().unwrap().as_ref().unwrap().seen.keys().filter(|key| key.0 == front.identity() && key.1 != crate::program::NO_DEF).count()
}
/// Discovery's pass ends with every owner checked: the four with errors reported, the others clean.
fn discovery_checks_every_owner(front: &TestFront, rx: &Receiver<GandalfEvent>, extra: usize) {
    let mut checked: Vec<_> = (0..4).map(|_| event(rx).error.owner).collect();
    checked.sort_unstable_by_key(|d| d.0);
    let mut expected: Vec<_> = ["a", "b", "c", "bad"].iter().map(|name| named(&front.prog, name)).collect();
    expected.sort_unstable_by_key(|d| d.0);
    assert_eq!(checked, expected);
    for name in ["clean".to_string()].into_iter().chain((0..extra).map(|i| format!("owner{i}"))) {
        assert_eq!(wait_verdict(front, named(&front.prog, &name)), FnVerdict::Clean, "`{name}`");
    }
}

/// Discovery queues a batch of owners per front read (one QUEUE lock for the batch, none under the
/// read) and releases the read between batches; the pass goes on until every owner is checked.
#[test]
fn discovery_releases_front_between_definitions_and_checks_all_owners() {
    if child("discovery_releases_front_between_definitions_and_checks_all_owners") { return; }
    // Observe the first batch at the next read. Another worker could finish
    // the discovery continuation while this reader waits at the barrier.
    WORKER_TARGET.store(1, Ordering::SeqCst);
    let front = TestFront::of(&many_owners(80), 2);
    let src: Arc<dyn FrontSource> = front.clone();
    let (subscription, rx) = subscribe();
    note_program(&front.prog.session.options, &src, front.epoch());
    front.ungate();
    front.entered.wait();
    // At the second front acquisition the first batch is queued: more than one owner (the one
    // owner per read of before), at most a chunk, of the 86.
    let owners = discovered(&front);
    assert!(owners > 1 && owners <= DISCOVERY_ENQUEUE_CHUNK, "discovery queued {owners} owners in its first front read");
    front.release.wait();
    discovery_checks_every_owner(&front, &rx, 80);
    unsubscribe(subscription);
    stop();
}

/// A front-end writer that waits during a discovery batch ends it after the first owner: the read
/// is released for the writer, and the pass resumes after it.
#[test]
fn discovery_stops_batch_when_writer_waiting() {
    if child("discovery_stops_batch_when_writer_waiting") { return; }
    let front = TestFront::of(&many_owners(80), 2);
    front.writer_call.store(1, Ordering::SeqCst);
    let src: Arc<dyn FrontSource> = front.clone();
    let (subscription, rx) = subscribe();
    note_program(&front.prog.session.options, &src, front.epoch());
    front.ungate();
    front.entered.wait();
    assert_eq!(discovered(&front), 1, "a waiting writer ends the batch after its first owner");
    front.release.wait();
    discovery_checks_every_owner(&front, &rx, 80);
    unsubscribe(subscription);
    stop();
}

/// Four workers check 64 queued bodies in parallel: each exactly once (a check in flight is never
/// taken again, nor queued again by a verdict wait), a settle answers once none is under way, the
/// workers park, and a run's end leaves the pool as a fresh process has it.
#[test]
fn gandalf_parallel_workers_dedup_in_flight_and_reset_cleanly() {
    if child("gandalf_parallel_workers_dedup_in_flight_and_reset_cleanly") { return; }
    let mut source = SOURCE.to_string();
    for i in 0..64 { source.push_str(&format!("fn e{i}(x: &mut i32) {{ let p = &mut *x; let q = &mut *x; *p = 1; *q = 2; }}\n")); }
    // the 10th check stops in its front read until released
    let front = TestFront::of(&source, 10);
    WORKER_TARGET.store(4, Ordering::SeqCst);
    let (subscription, rx) = subscribe();
    let defs: Vec<DefId> = (0..64).map(|i| front.enqueue(&format!("e{i}"), false)).collect();
    front.ungate();
    front.entered.wait();
    let mut owners: Vec<DefId> = (0..63).map(|_| event(&rx).error.owner).collect();
    // the other 63 are checked; the held one is the only check in flight
    while queued() != 0 || RUNNING.lock().unwrap().len() != 1 { std::thread::sleep(Duration::from_millis(5)); }
    let held = RUNNING.lock().unwrap()[0].2;
    let key = (front.identity(), held, front.epoch());
    assert!(!owners.contains(&held) && QUEUE.lock().unwrap().as_ref().unwrap().in_flight.contains(&key));
    // a verdict wait asks for it: it runs, so nothing is queued again
    let src: Arc<dyn FrontSource> = front.clone();
    assert_eq!(ask(&front.prog.session.options, &src, held, Vec::new(), front.epoch(), 7), None, "the held check is under way");
    assert_eq!(queued(), 0, "a check in flight is not queued again by a verdict wait");
    unwant(front.identity(), 7);
    // a check of the same key queued meanwhile is not taken while it is in flight
    {
        let mut guard = QUEUE.lock().unwrap();
        let q = guard.as_mut().unwrap();
        q.insert(Item { key, args: Some(Vec::new()), cache_key: None, src: src.clone(), discovery: 0 }, RANK_DEFAULT);
        assert!(q.pop().is_none(), "the queue gives no worker a key in flight");
        let at = q.rank_of.remove(&key).unwrap();
        q.order.remove(&at);
        q.items.remove(&at);
    }
    front.release.wait();
    owners.push(event(&rx).error.owner);
    owners.sort_unstable_by_key(|d| d.0);
    owners.dedup();
    let mut expected = defs.clone();
    expected.sort_unstable_by_key(|d| d.0);
    assert_eq!(owners, expected, "every body checked once");
    settle().recv().unwrap();
    assert_eq!((WORKERS_ACTIVE.load(Ordering::SeqCst), queued(), CHECKED.load(Ordering::SeqCst)), (0, 0, 64), "settled: none active, none queued, 64 checked");
    assert_eq!(WORKERS_SPAWNED.load(Ordering::SeqCst), 4, "the deep queue started the whole pool");
    while !worker_parked() { std::thread::sleep(Duration::from_millis(5)); }
    assert!(rx.try_recv().is_err(), "no body was checked twice");
    for def in &defs { assert!(matches!(verdict(front.identity(), *def, &[], front.epoch()), FnVerdict::Errors(_))); }
    unsubscribe(subscription);
    stop();
    // every worker leaves (none touches the statics while they are reset)
    while crate::run_threads::live_stacks().iter().any(|(name, _)| name.starts_with("gandalf")) { std::thread::sleep(Duration::from_millis(5)); }
    unsafe { reset_statics() };
    assert_eq!((WORKERS_SPAWNED.load(Ordering::SeqCst), WORKERS_PARKED.load(Ordering::SeqCst), WORKERS_ACTIVE.load(Ordering::SeqCst), WORKER_TARGET.load(Ordering::SeqCst)), (0, 0, 0, 0));
    assert!(running().is_none() && queued() == 0 && !worker_parked() && QUEUE.lock().unwrap().is_none());
    assert!(VERDICTS.iter().all(|shard| shard.lock().unwrap().is_empty()), "no verdict left");
    assert_eq!(verdict(front.identity(), defs[0], &[], front.epoch()), FnVerdict::Unchecked("not queued".into()));
}

#[test]
fn live_epoch_carries_verdicts_of_unreached_owners() {
    if child("live_epoch_carries_verdicts_of_unreached_owners") { return; }
    let front = TestFront::new(0);
    let clean = front.enqueue("clean", false); let edited = front.enqueue("a", false); let fail = front.enqueue("typefail", false);
    front.ungate();
    assert_eq!(wait_verdict(&front, clean), FnVerdict::Clean);
    assert!(matches!(wait_verdict(&front, edited), FnVerdict::Errors(_)));
    assert_eq!(wait_verdict(&front, fail), FnVerdict::Unchecked("typeck".into()));
    // a check's verdict shows before the worker counts it: the three counted first, or the last
    // one's count fell after the mark and read as a check of the carried owner (3 vs 2, 11-17)
    let checked0 = wait_checked(3);
    // queued (or already running) when the patch lands: its check counts at the new epoch
    let queued = front.enqueue("c", false);
    // a live patch of `a`: every other owner reads what it read before
    front.patch(&|d| if d == edited { Carry::Drop } else { Carry::Keep });
    assert_eq!(verdict(front.identity(), clean, &[], front.epoch()), FnVerdict::Clean);
    assert_eq!(verdict(front.identity(), fail, &[], front.epoch()), FnVerdict::Unchecked("typeck".into()));
    assert_eq!(verdict(front.identity(), edited, &[], front.epoch()), FnVerdict::Unchecked("not queued".into()));
    // noted again at the new epoch: the carried owner is not checked again, the edited one is
    front.enqueue("clean", false);
    assert_eq!(verdict(front.identity(), clean, &[], front.epoch()), FnVerdict::Clean);
    front.enqueue("a", false);
    assert!(matches!(wait_verdict(&front, edited), FnVerdict::Errors(_)));
    assert!(matches!(wait_verdict(&front, queued), FnVerdict::Errors(_)));
    assert_eq!(wait_checked(checked0 + 2) - checked0, 2, "the carried clean owner was checked again");
    stop();
}

#[test]
fn a_live_patch_only_asks_about_its_own_owners() {
    if child("a_live_patch_only_asks_about_its_own_owners") { return; }
    let front = TestFront::new(0);
    let world = TestFront::of(&[SOURCE, "fn helper() {} fn world_clean() {}"].concat(), 0);
    let clean = front.enqueue("clean", false);
    let world_clean = world.enqueue("world_clean", false);
    assert!(world_clean.0 as usize >= front.prog.defs.len(), "the world's owner must be outside the patched program's defs");
    front.ungate();
    world.ungate();
    assert_eq!(wait_verdict(&front, clean), FnVerdict::Clean);
    assert_eq!(wait_verdict(&world, world_clean), FnVerdict::Clean);

    let asked = std::cell::RefCell::new(Vec::new());
    front.patch(&|d| {
        asked.borrow_mut().push(d);
        Carry::Drop
    });
    assert_eq!(asked.into_inner(), [clean]);
    assert_eq!(verdict(front.identity(), clean, &[], front.epoch()), FnVerdict::Unchecked("not queued".into()));
    assert_eq!(verdict(world.identity(), world_clean, &[], world.epoch()), FnVerdict::Clean);
    stop();
}

/// A live patch that lands while the background pass still has checks queued: those of the owners
/// whose text it did not change stay queued, and each gets its verdict, stored under the key it was
/// queued with, or under none when the patch changed a declaration its owner may read. Dropped
/// with their file's changed fn, they were never queued again (no discovery below the aot levels):
/// the rest of an edited file went unchecked for the session, and the next start checked it (60
/// of a fixture's 95 fns, 11-19).
#[test]
fn a_patch_mid_pass_keeps_the_queued_checks_of_unchanged_owners() {
    if child("a_patch_mid_pass_keeps_the_queued_checks_of_unchanged_owners") { return; }
    let front = TestFront::new(0);
    // queued behind the quiet gate: none is checked before the patch
    let note = |name: &str, key: u128| {
        let def = named(&front.prog, name);
        let src: Arc<dyn FrontSource> = front.clone();
        note_compiled(&front.prog.session.options, &src, NoteFn { def, args: Vec::new(), cache_key: Some(key), epoch: front.epoch(), rank: None, cached: None });
        def
    };
    let (edited, same, clean, reads) = (note("a", 1), note("b", 2), note("clean", 3), note("typefail", 4));
    // a body edit of `a`: `b` and `clean` are its file's unchanged text; `typefail` stands for an
    // owner that reads a declaration the patch changed
    front.patch(&|d| if d == edited { Carry::Drop } else if d == reads { Carry::Again { keyed: false } } else { Carry::Again { keyed: true } });
    assert_eq!(verdict(front.identity(), edited, &[], front.epoch()), FnVerdict::Unchecked("not queued".into()), "the changed owner's check goes (the patch notes its code again)");
    for d in [same, clean, reads] {
        assert_eq!(verdict(front.identity(), d, &[], front.epoch()), FnVerdict::Pending, "{}: an unchanged owner's queued check stays queued", front.prog.def_path(d));
    }
    front.ungate();
    assert!(matches!(wait_verdict(&front, same), FnVerdict::Errors(_)), "the kept check reports its error");
    assert_eq!(wait_verdict(&front, clean), FnVerdict::Clean);
    assert_eq!(wait_verdict(&front, reads), FnVerdict::Unchecked("typeck".into()));
    assert_eq!(wait_checked(3), 3, "the dropped owner is not checked");
    let keys = take_verdict_keys();
    assert!(keys.contains(&(3, StoredVerdict::Clean)), "kept keyed: stored under the key it was queued with: {keys:?}");
    assert!(keys.iter().all(|(k, _)| *k != 4), "kept over a declaration it may read: stored under no key: {keys:?}");
    stop();
}

#[test]
fn round42_cancelled_gandalf_check_has_no_persisted_verdict() {
    if child("round42_cancelled_gandalf_check_has_no_persisted_verdict") { return; }
    let front = TestFront::new(1);
    let def = named(&front.prog, "clean");
    let src: Arc<dyn FrontSource> = front.clone();
    note_compiled(&front.prog.session.options, &src, NoteFn { def, args: Vec::new(), cache_key: Some(42), epoch: front.epoch(), rank: None, cached: None });
    front.ungate();
    front.entered.wait();
    let writer = crate::preempt::WriterWaiting::new();
    front.release.wait();
    while PREEMPTED.load(Ordering::Relaxed) == 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(verdict(front.identity(), def, &[], front.epoch()), FnVerdict::Pending);
    assert!(take_verdict_keys().is_empty());
    assert_eq!(CHECKED.load(Ordering::Relaxed), 0);
    drop(writer);
    assert_eq!(wait_verdict(&front, def), FnVerdict::Clean);
    assert!(take_verdict_keys().contains(&(42, StoredVerdict::Clean)));
    stop();
}

/// Two programs of one process (the application's and the proc-macro world's) each number their
/// crates from 0: a crate's user-types decision is its own, not that of the other program's crate
/// with the same number (an app crate after serde's derive: E0596 on `&mut self.values[i]`).
#[test]
fn a_crates_user_types_decision_is_not_another_programs_same_numbered_crate() {
    if child("a_crates_user_types_decision_is_not_another_programs_same_numbered_crate") { return; }
    use super::super::event::user_types_wanted;
    let (framework, _) = fixture("framework", SOURCE);
    let (app, _) = fixture("app", SOURCE);
    assert!(!user_types_wanted(&framework, 0), "the framework crate is no app crate");
    assert!(user_types_wanted(&app, 0), "the app's crate 0 keeps its user types");
    assert!(!user_types_wanted(&framework, 0), "and the framework's crate 0 still does not");
}

/// An owner's lone clean verdict is held without a table of its own (a whole check keeps one for
/// every body, so none is checked again) and reads, changes and drops as one of several does.
#[test]
fn an_owners_lone_clean_verdict_needs_no_table() {
    let (here, there): (ItemKey, ItemKey) = ((1, DefId(7), 3), (2, DefId(7), 3));
    let changed = FnVerdict::Unchecked("changed".into());
    let mut owner = Instances::None;
    assert!(owner.is_empty() && owner.get(&here).is_none(), "nothing recorded");
    owner.insert(here, FnVerdict::Clean);
    assert!(matches!(owner, Instances::Clean(_)), "a lone clean verdict made a table");
    assert_eq!((owner.get(&here), owner.get(&there), owner.len()), (Some(&FnVerdict::Clean), None, 1), "the clean verdict read");
    owner.insert(here, changed.clone());
    assert_eq!(owner.get(&here), Some(&changed), "the verdict replaced");
    owner.insert(here, FnVerdict::Clean);
    assert!(matches!(owner, Instances::Clean(_)), "clean again, alone");
    owner.insert(there, FnVerdict::Clean);
    assert_eq!((owner.get(&here), owner.get(&there), owner.len()), (Some(&FnVerdict::Clean), Some(&FnVerdict::Clean), 2), "two keys of one owner");
    owner.retain(|k| *k != there);
    assert_eq!((owner.keys(), owner.len()), (vec![here], 1), "one key retained");
    owner.insert(here, FnVerdict::Clean);
    owner.set_all(&changed);
    assert_eq!(owner.get(&here), Some(&changed), "every verdict changed");
    owner.remove(&there);
    assert_eq!(owner.len(), 1, "removing an absent key");
    owner.remove(&here);
    assert!(owner.is_empty(), "the last verdict removed");
}
