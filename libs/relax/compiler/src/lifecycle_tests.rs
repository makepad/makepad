//! One small app driven through a live session in this process: edits, callbacks from host
//! threads, O3 builds, runs that end and start again. Every order is chosen, none is raced for: a
//! test holds a thread at a `test_point!` (relax_base::test_points), does the other side's work,
//! and lets it go. Ended runs' heaps and static blocks stay poisoned, so a use after free faults.

use super::*;
use crate::domain::teardown_tests::{fixture_of, launch_with};
use crate::domain::{callback, foreign_enter, foreign_leave, foreign_scope_of, select, wait_thread_done, DomainId, ForeignSaved};
use crate::zone_alloc::domain as heap;
use relax_base::test_points::{self, hold, seen};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread::{JoinHandle, ThreadId};

const APP: &str = r#"
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
static OUT: AtomicU64 = AtomicU64::new(0);
fn out(k: usize) -> &'static AtomicU64 { unsafe { &(*(OUT.load(SeqCst) as *const [AtomicU64; 8]))[k] } }

/// Adds one to `.0` of the test's words as it is dropped, and reads a block of its run's heap.
struct Counted(usize, Vec<u64>);
impl Drop for Counted {
    fn drop(&mut self) { out(self.0).fetch_add(self.1.iter().sum::<u64>(), SeqCst); }
}
fn counted(k: usize) -> Counted { Counted(k, vec![0, 1, 0]) }
thread_local! { static KEPT: std::cell::RefCell<Option<Counted>> = const { std::cell::RefCell::new(None) }; }

#[inline(never)]
fn answer() -> u64 { 11 }
extern "C" fn ask() -> u64 {
    let v = vec![answer(); 40];
    v[39]
}
extern "C" fn keep() { KEPT.with(|k| *k.borrow_mut() = Some(counted(TLS))); }

#[inline(never)]
fn fails(_: *mut u64) {
    let _c = counted(UNWOUND);
    panic!("deliberate inner panic");
}
/// Unwinds with a host frame between it and an inner unwind.
fn fails_through_the_host(host: *mut u64) {
    let _c = counted(UNWOUND);
    let host: extern "C" fn() = unsafe { std::mem::transmute(host as usize) };
    host();
    panic!("deliberate outer panic");
}

fn app(p: *mut u64) {
    OUT.store(p as u64, SeqCst);
    let (ask, keep): (extern "C" fn() -> u64, extern "C" fn()) = (ask, keep);
    let worker = std::thread::Builder::new().name("kept-worker".into()).spawn(move || {
        keep();
        while out(WORKER_GO).load(SeqCst) == 0 { std::thread::yield_now(); }
    }).unwrap();
    drop(worker);
    out(KEEP).store(keep as usize as u64, SeqCst);
    out(ASK).store(ask as usize as u64, SeqCst);
    while out(STOP).load(SeqCst) == 0 {
        out(ANSWER).store(answer(), SeqCst);
        std::thread::yield_now();
    }
}
"#;

const ASK: usize = 0;
const KEEP: usize = 1;
const STOP: usize = 2;
const ANSWER: usize = 3;
const TLS: usize = 4;
const UNWOUND: usize = 5;
const WORKER_GO: usize = 6;

type Words = [AtomicU64; 8];

/// The app's unit; its runs share it, as a restart in place does.
struct App {
    // (process exit owns the runtime's teardown)
    unit: std::mem::ManuallyDrop<Box<Unit>>,
    entry: u64,
    root: std::path::PathBuf,
    text: String,
}

struct Run {
    id: DomainId,
    base: u64,
    main: JoinHandle<()>,
    words: &'static Words,
}

impl App {
    fn new() -> App {
        crate::borrowck::lazy::disable_gandalf();
        CHECK_FIRST.store(false, Ordering::Relaxed);
        let names = [("ASK", ASK), ("KEEP", KEEP), ("STOP", STOP), ("ANSWER", ANSWER), ("TLS", TLS), ("UNWOUND", UNWOUND), ("WORKER_GO", WORKER_GO)];
        let consts: String = names.iter().map(|(n, k)| format!("const {n}: usize = {k};\n")).collect();
        let text = format!("{APP}{consts}");
        let (mut unit, entry, root) = fixture_of(&text, "app");
        // (no count builds anything: a test asks for the O3 code it wants)
        if let Some(t) = &mut unit.tier1 { t.threshold = u64::MAX; }
        App { unit: std::mem::ManuallyDrop::new(unit), entry, root, text }
    }

    fn up(&mut self) -> *mut Unit { &mut **self.unit }

    fn def(&self, name: &str) -> DefId {
        let u = &self.unit;
        DefId(u.prog.defs.iter().rposition(|d| d.kind == DefKind::Fn && u.prog.syms.str(d.name) == name).unwrap() as u32)
    }

    fn slot(&mut self, name: &str) -> u32 {
        let def = self.def(name);
        owner::call(owner::Class::Program, || self.unit.fn_id(FnKey::Inst(def, vec![])))
    }

    fn code(&mut self, name: &str) -> u64 {
        let slot = self.slot(name);
        owner::call(owner::Class::Program, || self.unit.entry(slot))
    }

    /// A run of the app, up to its event loop.
    fn start(&mut self) -> Run {
        let words: &'static Words = Box::leak(Box::default());
        let entry = self.entry;
        let (id, base, main) = launch_with(&mut self.unit, entry, None, words.as_ptr() as u64);
        let run = Run { id, base, main, words };
        run.wait(ANSWER, |v| v != 0);
        run
    }

    /// The edit a save of the file makes: `answer` returns `to`.
    fn edit(&mut self, from: u64, to: u64) {
        let (path, text) = self.edited(from, to);
        let file = self.unit.prog.def(self.def("answer")).file;
        apply(Unit_(self.up()), file, path, text);
    }

    /// `edit` on a thread of its own, for a test that holds it part way.
    fn edit_beside(&mut self, from: u64, to: u64) -> JoinHandle<()> {
        let (path, text) = self.edited(from, to);
        let file = self.unit.prog.def(self.def("answer")).file;
        let up = Unit_(self.up());
        std::thread::spawn(move || apply(up, file, path, text))
    }

    fn edited(&mut self, from: u64, to: u64) -> (String, String) {
        let line = |v| format!("fn answer() -> u64 {{ {v} }}");
        assert!(self.text.contains(&line(from)));
        self.text = self.text.replace(&line(from), &line(to));
        (self.root.join("fixture.rs").to_string_lossy().into_owned(), self.text.clone())
    }
}

impl Drop for App {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); }
}

/// The unit stays where it is until the process ends, and the runtime orders the work on it.
#[derive(Clone, Copy)]
struct Unit_(*mut Unit);
unsafe impl Send for Unit_ {}
impl Unit_ {
    fn get(self) -> *mut Unit { self.0 }
}

fn apply(up: Unit_, file: u32, path: String, text: String) {
    let patch = unsafe { crate::reload::apply(up.get(), vec![crate::reload::Edit { file, path, src: text.into_bytes() }]) };
    assert_eq!(patch.rung, crate::reload::Rung::Patch, "{:?}", patch.lines);
}

impl Run {
    fn word(&self, k: usize) -> u64 { self.words[k].load(Ordering::SeqCst) }

    /// Waits for what the app is about to do: its next turn, or a first compile.
    fn wait(&self, k: usize, there: impl Fn(u64) -> bool) {
        let t0 = std::time::Instant::now();
        while !there(self.word(k)) {
            assert!(t0.elapsed().as_secs() < 60, "word {k} stayed {}", self.word(k));
            std::thread::yield_now();
        }
    }

    /// `ask` as native code calls it, on a thread that is in the run.
    fn asker(&self) -> impl Fn() -> u64 + Copy + Send + 'static {
        let ask: extern "C" fn() -> u64 = unsafe { std::mem::transmute(self.word(ASK) as usize) };
        move || ask()
    }

    fn end_worker(&self) { self.words[WORKER_GO].store(1, Ordering::SeqCst); }

    /// The app's window closes. Its threads end by themselves, the last one with the domain.
    fn close(&self) {
        self.end_worker();
        self.words[STOP].store(1, Ordering::SeqCst);
    }

    /// Until nothing of the run is left.
    fn ended(self) {
        self.main.join().unwrap();
        wait_thread_done(self.id);
        assert_eq!(self.words[TLS].load(Ordering::SeqCst), 1, "the worker's thread-local was dropped once");
    }
}

/// A thread of the host's that outlives every run, as a connection's reader or an audio thread
/// does. It does one job at a time.
struct Host {
    jobs: Sender<Box<dyn FnOnce() + Send>>,
    thread: JoinHandle<()>,
}

impl Host {
    fn new() -> Host {
        let (jobs, todo) = channel::<Box<dyn FnOnce() + Send>>();
        Host { jobs, thread: std::thread::spawn(move || for job in todo { job() }) }
    }

    fn id(&self) -> ThreadId { self.thread.thread().id() }

    /// Starts `f` there; its answer comes by the receiver.
    fn begin<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> Receiver<R> {
        let (tx, rx) = channel();
        self.jobs.send(Box::new(move || { let _ = tx.send(f()); })).unwrap();
        rx
    }

    fn run<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> R {
        self.begin(f).recv().expect("the host thread's job panicked")
    }

    fn end(self) {
        drop(self.jobs);
        self.thread.join().unwrap();
    }
}

const BLOCK: usize = 300;

/// A block of the heap the thread is in, filled.
fn block() -> usize {
    unsafe {
        let p = heap::program_alloc(BLOCK, 8);
        std::ptr::write_bytes(p, 7, BLOCK);
        p as usize
    }
}

/// Checks and frees a block, and takes another.
fn turn(p: usize) -> usize {
    unsafe {
        let p = p as *mut u8;
        assert!(std::slice::from_raw_parts(p, BLOCK).iter().all(|&b| b == 7), "the block kept its bytes");
        heap::program_dealloc(p, BLOCK, 8);
    }
    block()
}

fn in_no_heap() -> bool { heap::current().is_null() }

fn enter_scope(scope: u64) -> [u64; 3] { foreign_enter(scope).into_words() }

/// #14398. A host thread is inside the run's heap, with blocks there, through a live edit, the
/// run's end and the next run's start. The heap waits for it, and goes when it leaves.
#[test]
fn a_restart_waits_with_the_heap_a_host_thread_is_in() {
    isolated_test!(a_restart_waits_with_the_heap_a_host_thread_is_in);
    test_points::begin();
    let mut app = App::new();
    let host = Host::new();
    let first = app.start();
    let scope = foreign_scope_of(first.base);
    let ask = first.asker();
    let (outside, p, answer) = host.run(move || (enter_scope(scope), block(), ask()));
    assert_eq!(answer, 11);
    app.edit(11, 12);
    let ask = first.asker();
    let (p, answer) = host.run(move || (turn(p), ask()));
    assert_eq!(answer, 12, "the edit reaches a thread that was in the app before it");

    // the run's end stands right before it gives the heap up, and the host thread goes on in it
    let freeing = hold("before-zone-free", None);
    first.close();
    freeing.wait();
    let p = host.run(move || turn(p));
    freeing.release();
    first.ended();
    assert_eq!(seen("zone-freed"), 0, "the heap stays for the thread inside it");
    let p = host.run(move || turn(p));

    let second = app.start();
    assert_eq!(second.word(ANSWER), 12, "the next run starts with the edit");
    host.run(move || turn(p));
    let scope = foreign_scope_of(second.base);
    let ask = second.asker();
    let (saved, answer) = host.run(move || (enter_scope(scope), ask()));
    assert_eq!((answer, seen("zone-freed")), (12, 1), "the old heap goes as its last thread leaves");
    assert!(host.run(move || { foreign_leave(ForeignSaved::from_words(saved)); in_no_heap() }), "a heap that went takes no thread back in");
    host.run(move || foreign_leave(ForeignSaved::from_words(outside)));
    second.close();
    second.ended();
    assert_eq!(seen("zone-freed"), 2, "with no thread inside, the heap goes with its run");
    host.end();
}

/// #14398, from the other side: the run ends while a host thread is on its way in, between
/// reading that the run lives and entering its heap. And the last thread leaves a heap while its
/// owner gives it up.
#[test]
fn a_host_thread_enters_no_heap_that_went() {
    isolated_test!(a_host_thread_enters_no_heap_that_went);
    test_points::begin();
    let mut app = App::new();
    let host = Host::new();
    for (n, point) in ["foreign-enter", "zone-enter"].into_iter().enumerate() {
        let run = app.start();
        let scope = foreign_scope_of(run.base);
        let entering = hold(point, Some(host.id()));
        let entered = host.begin(move || {
            let saved = enter_scope(scope);
            let free = in_no_heap();
            foreign_leave(ForeignSaved::from_words(saved));
            free
        });
        entering.wait();
        run.close();
        run.ended();
        assert_eq!(seen("zone-freed"), n + 1);
        entering.release();
        assert!(entered.recv().unwrap(), "held at {point}, the thread entered a freed heap");
    }

    let run = app.start();
    let scope = foreign_scope_of(run.base);
    let saved = host.run(move || enter_scope(scope));
    let leaving = hold("zone-leave", Some(host.id()));
    let left = host.begin(move || foreign_leave(ForeignSaved::from_words(saved)));
    leaving.wait();
    run.close();
    run.ended();
    assert_eq!(seen("zone-freed"), 2, "the thread still counts as inside");
    leaving.release();
    left.recv().unwrap();
    assert_eq!(seen("zone-freed"), 3, "it freed the heap as it left");
    host.end();
}

/// #14400. A native thread names the app's block and is in no heap (a pooled launch's default
/// block is the app's own). A call into the app leaves it as it was, whatever happens to the app
/// meanwhile, so the app's heap goes with its run.
#[test]
fn a_callback_puts_its_thread_back_in_no_heap() {
    isolated_test!(a_callback_puts_its_thread_back_in_no_heap);
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Meanwhile { Nothing, Edit, End, EndAsItLeaves }
    test_points::begin();
    let mut app = App::new();
    let host = Host::new();
    let mut now = 11;
    for (n, meanwhile) in [Meanwhile::Nothing, Meanwhile::Edit, Meanwhile::End, Meanwhile::EndAsItLeaves].into_iter().enumerate() {
        let run = app.start();
        let (base, ask) = (run.base, run.asker());
        let point = if meanwhile == Meanwhile::EndAsItLeaves { "callback-leaving" } else { "callback-entered" };
        let calling = hold(point, Some(host.id()));
        let called = host.begin(move || {
            select(base);
            let scope = callback().expect("the app runs");
            unsafe { heap::enter(std::ptr::null()) };
            let answer = scope.call(|| { assert!(!in_no_heap(), "the call runs in the app's heap"); ask() });
            (answer, in_no_heap(), crate::domain::current() == base)
        });
        calling.wait();
        match meanwhile {
            Meanwhile::Nothing => {}
            Meanwhile::Edit => { app.edit(now, now + 1); now += 1; }
            Meanwhile::End | Meanwhile::EndAsItLeaves => {
                run.close();
                // (the call is registered: the run waits for it with its statics and heap)
                while !run.main.is_finished() { std::thread::yield_now(); }
                assert_eq!(seen("zone-freed"), n, "the run's heap stays for the call");
            }
        }
        calling.release();
        assert_eq!(called.recv().unwrap(), (Some(now), true, true), "{meanwhile:?}: (answer, in no heap after, block as before)");
        run.close();
        run.ended();
        assert_eq!(seen("zone-freed"), n + 1, "{meanwhile:?}: the call left its thread in the app's heap");
    }
    host.end();
}

/// The app runs on, and calls come in, while an edit's code is built and not yet installed: they
/// get the old code, whole, and the next ones the new.
#[test]
fn calls_run_the_old_code_until_the_patch_is_in() {
    isolated_test!(calls_run_the_old_code_until_the_patch_is_in);
    test_points::begin();
    let mut app = App::new();
    let host = Host::new();
    let run = app.start();
    let scope = foreign_scope_of(run.base);
    let ask = run.asker();
    let call = move || { let saved = foreign_enter(scope); let v = ask(); foreign_leave(saved); v };
    assert_eq!(host.run(call), 11);
    let built = hold("patch-built", None);
    let edit = app.edit_beside(11, 12);
    built.wait();
    assert_eq!(host.run(call), 11);
    run.words[ANSWER].store(0, Ordering::SeqCst);
    run.wait(ANSWER, |v| v != 0);
    assert_eq!(run.word(ANSWER), 11, "the app's loop turns on its old code");
    built.release();
    edit.join().unwrap();
    assert_eq!(host.run(call), 12);
    run.wait(ANSWER, |v| v == 12);
    run.close();
    run.ended();
    host.end();
}

/// An O3 build is done and not yet installed when an edit replaces the body it was made from, with
/// the app calling it all along: the build is dropped, and the edit's own O3 code stays. The next
/// edit replaces that too.
#[test]
fn an_o3_build_an_edit_overtook_is_dropped() {
    isolated_test!(an_o3_build_an_edit_overtook_is_dropped);
    test_points::begin();
    let mut app = App::new();
    let run = app.start();
    let slot = app.slot("answer");
    let up = Unit_(app.up());
    let build = move || std::thread::spawn(move || unsafe { compile_tier1(up.get(), slot) });
    let is_o3 = |app: &App| app.unit.fns[slot as usize].is_o3(Ordering::Acquire);

    let built = hold("tier-up-built", None);
    let o3 = build();
    built.wait();
    app.edit(11, 12);
    run.wait(ANSWER, |v| v == 12);
    built.release();
    assert!(!o3.join().unwrap(), "the old body's O3 code went in over the edit");
    assert!(is_o3(&app), "the edit installed O3 code");
    run.words[ANSWER].store(0, Ordering::SeqCst);
    run.wait(ANSWER, |v| v != 0);
    assert_eq!(run.word(ANSWER), 12);
    app.edit(12, 13);
    run.wait(ANSWER, |v| v == 13);
    assert!(is_o3(&app));
    run.close();
    run.ended();
}

/// A panic unwinds the app's frames, the host's between them, and the app's again, in a callback
/// on a host thread, while the run ends. Every frame's drops run, then the thread-local the call
/// left, all before the heap goes. And a worker that is in its thread-local's destructor holds the
/// heap as well.
#[test]
fn a_run_ends_after_the_unwinds_and_thread_locals_in_it() {
    isolated_test!(a_run_ends_after_the_unwinds_and_thread_locals_in_it);
    static INNER: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
    /// Host code the app calls, which calls into the app and gets its panic.
    extern "C" fn host_between() {
        let [up, base, code] = INNER.each_ref().map(|w| w.load(Ordering::SeqCst));
        let r = unsafe { call_jit_in(up as *mut Unit, base, code, 0) };
        assert!(r.is_err_and(|p| p.message.contains("deliberate inner panic")));
        assert_eq!(crate::domain::current(), base, "the unwind left the thread in the run");
    }
    test_points::begin();
    let mut app = App::new();
    let host = Host::new();
    let run = app.start();
    let (inner, outer) = (app.code("fails"), app.code("fails_through_the_host"));
    let (up, base) = (Unit_(app.up()), run.base);
    for (w, v) in INNER.iter().zip([up.get() as u64, base, inner]) { w.store(v, Ordering::SeqCst); }
    let keep: extern "C" fn() = unsafe { std::mem::transmute(run.word(KEEP) as usize) };

    // (the call's own thread-locals are drained as it leaves)
    let draining = hold("tls-drain", Some(host.id()));
    let called = host.begin(move || {
        select(base);
        let scope = callback().expect("the app runs");
        unsafe { heap::enter(std::ptr::null()) };
        let message = scope.call(|| {
            keep();
            let r = unsafe { call_jit_in(up.get(), base, outer, host_between as *const () as usize as u64) };
            assert!(!in_no_heap(), "the unwind left the thread in the run's heap");
            r.err().map(|p| p.message)
        });
        (message, in_no_heap())
    });
    draining.wait();
    assert_eq!((run.word(UNWOUND), run.word(TLS)), (2, 0));
    run.words[STOP].store(1, Ordering::SeqCst);
    while !run.main.is_finished() { std::thread::yield_now(); }
    draining.release();
    let (message, outside) = called.recv().unwrap();
    assert!(message.flatten().is_some_and(|m| m.contains("deliberate outer panic")));
    assert!(outside);
    assert_eq!((run.word(TLS), seen("zone-freed")), (1, 0), "the call's thread-local went; the worker holds the run");

    let draining = hold("tls-drain", None);
    run.end_worker();
    draining.wait();
    assert_eq!((run.word(TLS), seen("zone-freed")), (1, 0));
    draining.release();
    while !run.main.is_finished() { std::thread::yield_now(); }
    wait_thread_done(run.id);
    assert_eq!((run.word(TLS), seen("zone-freed")), (2, 1), "the worker's thread-local went, then the heap");
    host.end();
}

const STORED: &str = r#"
struct Tagged<T> { value: T, tag: u64 }
struct Left(u64);
struct Right(u32);
#[inline(never)]
fn tag<T>(t: &Tagged<T>) -> u64 { t.tag }
fn settle(out: &mut u64) { *out = tag(&Tagged { value: Left(1), tag: 1 }); }
const fn squares() -> [u64; 8] {
    let mut v = [0; 8];
    let mut i = 0;
    while i < 8 { v[i] = (i * i) as u64; i += 1; }
    v
}
const SQUARES: [u64; 8] = squares();
fn reads(out: &mut u64) { let i = *out as usize; *out = (&SQUARES)[i]; }
// (no promoted constants: only the owner makes those)
fn generic(out: &mut u64) {
    let left = Tagged { value: Left(*out), tag: 6 };
    let right = Tagged { value: Right(*out as u32), tag: 3 };
    *out = tag(&left) ^ tag(&right);
}
"#;

/// #14406's shape: the owner has the cache out of the unit, storing a constant, while a helper
/// lowers another body. The helper must not take the session for one without a cache: the calls
/// it lowered would name bodies shared by shape, which no cache can store, and be lost.
#[test]
fn a_body_lowered_while_the_cache_is_out_is_stored() {
    isolated_test!(a_body_lowered_while_the_cache_is_out_is_stored);
    test_points::begin();
    crate::borrowck::lazy::disable_gandalf();
    let (unit, _, root) = fixture_of(STORED, "settle");
    let mut app = App { unit: std::mem::ManuallyDrop::new(unit), entry: 0, root, text: String::new() };
    let up = Unit_(app.up());
    unsafe { set_runtime_unit(up.get()) };
    let (settle, reads, generic) = (app.slot("settle"), app.slot("reads"), app.slot("generic"));
    let build = move |id: u32| assert_ne!(unsafe { compile_slot(up.get(), id) }, 0);
    let cache = crate::cache::tests::open_test_cache(&app.unit, &app.root.join("store"));
    owner::call(owner::Class::Program, || app.unit.set_cache(cache));
    build(settle);

    let front = app.unit.front.clone();
    let taken = hold("cache-taken", None);
    let storing = std::thread::spawn(move || build(reads));
    taken.wait();
    let helper = front.clone();
    assert!(std::thread::spawn(move || prefront_slot(&helper, generic)).join().unwrap(), "the helper lowers with the cache out");
    taken.release();
    storing.join().unwrap();

    build(generic);
    let tags: Vec<u32> = owner::call(owner::Class::Program, || {
        let u = &**app.unit;
        (0..u.fns.len() as u32).filter(|&id| matches!(u.fns[id as usize].key(), FnKey::Inst(d, args) if !args.is_empty() && u.prog.name(*d) == "tag")).collect()
    });
    for &id in &tags { build(id); }
    let lost = owner::call(owner::Class::Program, || {
        let u = &mut **app.unit;
        u.flush_cache_records();
        let mut cache = u.cache.take().unwrap();
        let lost: Vec<String> = tags.iter().chain([&reads, &generic]).filter(|&&id| !matches!(cache.slot_entry_rank(u, id), Some(Some(_))))
            .map(|&id| u.fns[id as usize].name().to_string()).collect();
        u.cache = Some(cache);
        (tags.len(), lost)
    });
    assert_eq!(lost, (2, Vec::new()), "every body that was compiled is stored");
}
