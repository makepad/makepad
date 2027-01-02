//! Live test entry marks. Only executed slots and their compiled inline trees contribute.

use crate::jit::{FnKey, Unit};
use crate::program::{DefId, DefKind};
use crate::fxhash::{HashMap as FxMap, HashSet as FxSet};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::*};

/// A byte per slot, in 64K banks: the full u32 slot space without a fixed function limit.
const BANK: usize = 1 << 16;
pub(crate) const TLS_ENTERED: u32 = 24;

struct Bitmap {
    table: Box<[AtomicU64]>,
    banks: HashMap<usize, Box<[AtomicU8]>>,
}

impl Bitmap {
    fn new(banks: &HashSet<usize>) -> Self {
        let mut b = Self { table: (0..BANK).map(|_| AtomicU64::new(0)).collect(), banks: HashMap::new() };
        for &bank in banks { b.grow(bank); }
        b
    }

    fn grow(&mut self, bank: usize) {
        if self.banks.contains_key(&bank) { return; }
        let bytes: Box<[AtomicU8]> = (0..BANK).map(|_| AtomicU8::new(0)).collect();
        self.table[bank].store(bytes.as_ptr() as u64, Release);
        self.banks.insert(bank, bytes);
    }

    fn read(&self, slots: &mut HashSet<u32>, clear: bool) {
        for (&bank, bytes) in &self.banks {
            for (i, byte) in bytes.iter().enumerate() {
                if byte.load(Relaxed) != 0 {
                    slots.insert((bank * BANK + i) as u32);
                    if clear { byte.store(0, Relaxed); }
                }
            }
        }
    }
}

struct Capture {
    index: usize,
    complete: AtomicBool,
    invalid: AtomicBool,
    /// Includes children reserved before the OS starts them and thread-local destructors.
    active: AtomicUsize,
    slots: Mutex<HashSet<u32>>,
}

struct Thread {
    bitmap: Bitmap,
    test: Option<Arc<Capture>>,
}

#[derive(Default)]
struct State {
    banks: HashSet<usize>,
    threads: HashMap<u64, Thread>,
    tests: Vec<Option<Arc<Capture>>>,
    unattributed: HashSet<u32>,
    /// Union across installed versions; old frames may still enter their inlinees.
    inlined: HashMap<u32, HashSet<u32>>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
fn state() -> &'static Mutex<State> { STATE.get_or_init(|| Mutex::new(State::default())) }

/// The forking thread holds STATE across a plain fork (jit.rs `fork_prepare`), so the child
/// inherits it free. Every thread's start and end and every test's start take it, and a fork
/// while another thread of the parent held it left it held in the child for good: the child's
/// first compile, which publishes its slot's bank (`slot`), hung (sync's held_mutex_sites with
/// the package's other tests running, 11-30). Capture's `slots` locks are taken only under it.
#[cfg(unix)]
mod fork {
    use super::*;
    use std::cell::Cell;
    use std::sync::MutexGuard;

    thread_local! { static HELD: Cell<Option<MutexGuard<'static, State>>> = const { Cell::new(None) }; }

    pub(crate) fn fork_prepare() {
        let held = state().lock().unwrap_or_else(|e| e.into_inner());
        HELD.with(|h| h.set(Some(held)));
    }

    /// Releases it after the fork, in the parent and in the child.
    pub(crate) fn fork_release() { drop(HELD.with(Cell::take)); }

    /// Whether STATE is free now (settle_tests probes it across prepare and release).
    #[cfg(test)]
    pub(crate) fn fork_lock_free() -> bool { state().try_lock().is_ok() }
}
#[cfg(unix)]
pub(crate) use fork::{fork_prepare, fork_release};
#[cfg(all(unix, test))]
pub(crate) use fork::fork_lock_free;

pub(super) fn pending(index: usize) {
    if let Some(t) = &state().lock().unwrap().tests[index] { t.complete.store(false, Release); }
}

pub(super) fn reset(len: usize) {
    let _k = crate::zone_alloc::kept();
    state().lock().unwrap().tests = (0..len).map(|_| None).collect();
}

/// Publish banks before any code naming their slots can run.
pub(crate) fn slot(id: u32) {
    let _k = crate::zone_alloc::kept();
    let mut s = state().lock().unwrap();
    let bank = id as usize / BANK;
    if s.banks.insert(bank) {
        for thread in s.threads.values_mut() { thread.bitmap.grow(bank); }
    }
}

pub(crate) fn note(id: u32, deps: impl Iterator<Item = u32>) {
    if !super::live::enabled() { return; }
    let _k = crate::zone_alloc::kept();
    state().lock().unwrap().inlined.entry(id).or_default().extend(deps.filter(|&c| c != id));
}

pub(crate) fn init(block: u64) {
    if !super::live::enabled() { return; }
    let _k = crate::zone_alloc::kept();
    let mut s = state().lock().unwrap();
    let bitmap = Bitmap::new(&s.banks);
    unsafe { *((block + TLS_ENTERED as u64) as *mut u64) = bitmap.table.as_ptr() as u64; }
    s.threads.insert(block, Thread { bitmap, test: None });
}

fn collect(s: &mut State, thread: &Thread, clear: bool) {
    match &thread.test {
        Some(t) if s.tests.get(t.index).and_then(Option::as_ref).is_some_and(|c| Arc::ptr_eq(c, t)) =>
            thread.bitmap.read(&mut t.slots.lock().unwrap(), clear),
        _ => thread.bitmap.read(&mut s.unattributed, clear),
    }
}

/// The thread's block moved (jit.rs window_tls_block): its record follows it.
pub(crate) fn moved(old: u64, new: u64) {
    if !super::live::enabled() { return; }
    let _k = crate::zone_alloc::kept();
    let mut s = state().lock().unwrap();
    if let Some(thread) = s.threads.remove(&old) { s.threads.insert(new, thread); }
}

pub(crate) fn exit(block: u64) {
    if !super::live::enabled() { return; }
    let _k = crate::zone_alloc::kept();
    let mut s = state().lock().unwrap();
    if let Some(thread) = s.threads.remove(&block) {
        collect(&mut s, &thread, false);
        if let Some(t) = thread.test { t.active.fetch_sub(1, Release); }
    }
}

/// The harness starts recording before catch_unwind and seals it after the outcome is captured.
pub(super) extern "C" fn test(index: usize, done: u32) {
    crate::jit::host_boundary("test reach", || {
        let _k = crate::zone_alloc::kept();
        let block = crate::jit::first_block(crate::jit::tls_block());
        let mut s = state().lock().unwrap();
        if done == 0 {
            let thread = s.threads.remove(&block).unwrap();
            collect(&mut s, &thread, true);
            if let Some(t) = thread.test { t.active.fetch_sub(1, Release); }
            let t = s.tests[index].get_or_insert_with(|| Arc::new(Capture {
                index, complete: AtomicBool::new(false), invalid: AtomicBool::new(false), active: AtomicUsize::new(0), slots: Mutex::new(HashSet::new()),
            })).clone();
            if t.active.load(Acquire) == 0 {
                t.slots.lock().unwrap().clear();
                t.invalid.store(false, Relaxed);
            }
            t.complete.store(false, Relaxed);
            t.active.fetch_add(1, Relaxed);
            s.threads.insert(block, Thread { bitmap: thread.bitmap, test: Some(t) });
        } else if let Some(t) = &s.threads[&block].test {
            t.complete.store(done == 1, Release);
        }
    });
}

/// Faulting children invalidate their parent's reach even if the test catches the join error.
pub(crate) fn fault() {
    let block = crate::jit::first_block(crate::jit::tls_block_if_any());
    if let Some(t) = state().lock().unwrap().threads.get(&block).and_then(|t| t.test.as_ref()) {
        t.invalid.store(true, Release);
    }
}

/// A spawn owns a reservation until adoption or failure, so a delayed child is never missed.
pub(crate) extern "C" fn inherit() -> usize {
    if !super::live::enabled() { return 0; }
    crate::jit::host_boundary("test inherit", || {
        let s = state().lock().unwrap();
        let t = s.threads.get(&crate::jit::first_block(crate::jit::tls_block_if_any())).and_then(|t| t.test.clone());
        match t {
            Some(t) => { t.active.fetch_add(1, Relaxed); Arc::into_raw(t) as usize }
            None => 0,
        }
    })
}

pub(crate) extern "C" fn adopt(token: usize) {
    if token == 0 { return; }
    crate::jit::host_boundary("test adopt", || {
        let _k = crate::zone_alloc::kept();
        let block = crate::jit::first_block(crate::jit::tls_block());
        let mut s = state().lock().unwrap();
        let mut thread = s.threads.remove(&block).unwrap();
        collect(&mut s, &thread, true);
        if let Some(t) = thread.test { t.active.fetch_sub(1, Release); }
        thread.test = Some(unsafe { Arc::from_raw(token as *const Capture) });
        s.threads.insert(block, thread);
    });
}

pub(crate) extern "C" fn cancel(token: usize) {
    if token == 0 { return; }
    let t = unsafe { Arc::from_raw(token as *const Capture) };
    t.active.fetch_sub(1, Release);
}

/// What the tests reached, as their captures say when it is read.
pub(super) struct Reach {
    /// per test: the slots it entered
    tests: Vec<HashSet<u32>>,
    /// per test: its capture did not complete, or it started a process (an app it drives): what
    /// that process runs is reach no capture here sees
    pub open: Vec<bool>,
    unattributed: HashSet<u32>,
    /// the slots of each definition reached
    slots: FxMap<DefId, Vec<u32>>,
    /// the slots whose code holds or passes on to a slot
    hosts: FxMap<u32, Vec<u32>>,
}

/// Where a definition runs.
pub(super) struct Runs {
    /// per test
    pub tests: Vec<bool>,
    /// outside every test's capture
    pub unattributed: bool,
}

impl Reach {
    pub(super) fn of(&self, defs: &[DefId]) -> Runs {
        let mut seen: FxSet<u32> = Default::default();
        let mut todo: Vec<u32> = defs.iter().filter_map(|d| self.slots.get(d)).flatten().copied().collect();
        while let Some(id) = todo.pop() {
            if seen.insert(id) { todo.extend(self.hosts.get(&id).into_iter().flatten()); }
        }
        let meets = |slots: &HashSet<u32>| if slots.len() < seen.len() { slots.iter().any(|id| seen.contains(id)) } else { seen.iter().any(|id| slots.contains(id)) };
        Runs { tests: self.tests.iter().map(meets).collect(), unattributed: meets(&self.unattributed) }
    }
}

/// std's process spawn (every `Command` spawn ends in its `spawn_now`).
fn spawns(u: &Unit, d: DefId) -> bool {
    let def = u.prog.def(d);
    u.prog.syms.str(def.name) == "spawn_now" && u.prog.syms.str(u.prog.crates[def.krate as usize].name) == "std"
}

/// Generic instances and closure bodies belong to the edited definition, not the instance.
fn definition(u: &Unit, mut id: u32) -> Option<DefId> {
    loop {
        if id as usize >= u.fns.len() { return None; }
        let mut d = match u.fns[id as usize].key() {
            FnKey::Inst(d, _) => *d,
            FnKey::Closure(_, _, parent) | FnKey::Sandbox(parent) | FnKey::Plain(parent) | FnKey::Ctfe(parent) => { id = *parent; continue; }
            FnKey::Shim(s) => match s.kind {
                relax_types::instance::ShimKind::ClosureOnce { closure, .. } => closure,
                _ => s.kind.def_id(),
            },
            FnKey::Glue(..) => return None,
        };
        while u.prog.def(d).kind == DefKind::Closure { d = u.prog.def(d).parent; }
        return Some(d);
    }
}

/// Read live worker marks atomically; unfinished roots or children keep reach open.
pub(super) fn snapshot(u: &Unit) -> Reach {
    let _k = crate::zone_alloc::kept();
    let mut s = state().lock().unwrap();
    let threads = std::mem::take(&mut s.threads);
    for thread in threads.values() { collect(&mut s, thread, false); }
    s.threads = threads;
    let mut open = Vec::with_capacity(s.tests.len());
    let tests: Vec<HashSet<u32>> = s.tests.iter().map(|t| {
        open.push(t.as_ref().is_none_or(|t| !t.complete.load(Acquire) || t.invalid.load(Acquire) || t.active.load(Acquire) != 0));
        t.as_ref().map(|t| t.slots.lock().unwrap().clone()).unwrap_or_default()
    }).collect();
    let mut r = Reach { tests, open, unattributed: s.unattributed.clone(), slots: Default::default(), hosts: Default::default() };
    // every reached slot once, whatever the number of tests that reach it
    let mut seen: FxSet<u32> = Default::default();
    let mut todo: Vec<u32> = r.tests.iter().flatten().chain(&r.unattributed).copied().collect();
    let bridge = u.hydrate.pool_bridge();
    while let Some(id) = todo.pop() {
        if !seen.insert(id) { continue; }
        if let Some(d) = definition(u, id) { r.slots.entry(d).or_default().push(id); }
        let from = todo.len();
        if let Some(deps) = s.inlined.get(&id) { todo.extend(deps); }
        // The private linker installs before the harness records any calls. Keep its
        // original copies and forwards in the union even after an edit detaches an
        // alias. A body call reaches its callee past the entry that marks it.
        // Ordinary references and address-taken edges are not execution marks.
        if let Some(b) = bridge {
            if let Some(hit) = b.installed(id) {
                todo.extend(&hit.object.links.inlined);
                todo.extend(&hit.object.links.body_calls);
                if let Some(target) = b.symbol(id).and_then(|sym| b.binding(sym)).and_then(|row| row.forward) {
                    if let Some(phys) = b.slot(target) { todo.push(phys); }
                }
            }
        }
        for &dep in &todo[from..] { r.hosts.entry(dep).or_default().push(id); }
    }
    let spawns: Vec<DefId> = r.slots.keys().copied().filter(|&d| spawns(u, d)).collect();
    let spawned = r.of(&spawns).tests;
    for (open, spawned) in r.open.iter_mut().zip(spawned) { *open |= spawned; }
    r
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&STATE, OnceLock::new());
}

#[cfg(all(test, unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
mod tests {
    use super::*;
    use crate::cache::{pool_bind, pool_cert as cert, pool_identity as ident, pool_pack as pack,
        pool_publish::{PublishRequest, PublishOutcome}, pool_symbols::{DefBytes, Node, SymArena}, PoolBackendMode};
    use crate::jit::{self, pool_link::{dictionary, PoolHost, PoolLinkError, PoolLinkRequest}};
    use pack::tests::{d, family, fn_record, install, seal, verdict};
    use relax_pool_wire::{Digest32, LoweringMode, NeverCancel, SourceFence, TierRank, index::Identity};

    struct Facts;
    impl cert::FactEnv for Facts {
        fn answer(&self, _: cert::ReadKind, _: &cert::Subject, context: &Digest32) -> Option<cert::Fact> {
            Some(cert::Fact::Digest(*context))
        }
        fn graph_env(&self) -> Option<Digest32> { None }
    }

    #[test]
    fn desktop_pool_wrapper_reach_and_first_edit() {
        isolated_test!(desktop_pool_wrapper_reach_and_first_edit);
        crate::borrowck::lazy::disable_gandalf();
        super::super::live::start(None).unwrap();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let mut session = crate::Session::default();
        session.options.live = true;
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let session = Arc::new(session);
        let src = "#![no_std]\npub fn host() -> u64 { leaf() } pub fn leaf() -> u64 { 42 }";
        let mut prog = crate::program::Program::new(&session);
        prog.sources = Arc::new(prog.sources.overlay("src/lib.rs", Arc::from(src.as_bytes())));
        prog.load_crate("linked", "src/lib.rs", 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let anchors = crate::dirs::Anchors::current("");
        let root = ident::CrateLogicalId(d(1));
        let defs: Vec<_> = (0..prog.defs.len() as u32).map(DefId).collect();
        let mut arena = SymArena::new();
        let mut bindings = Vec::new();
        let [(host, host_def), (leaf, leaf_def)] = ["host", "leaf"].map(|name| {
            let def = *defs.iter().find(|&&id| prog.name(id) == name).unwrap();
            let path = ident::DefPathId::of(&prog, root, def, &anchors).unwrap();
            let key = arena.intern(root.0, Node::Instance { def: DefBytes(path.bytes().into()), args: vec![] }).unwrap();
            let mut identity = Vec::new();
            arena.identity(root.0, key, &mut Vec::new()).encode(&mut identity).unwrap();
            bindings.push(pack::BindingSpec { identity: identity.into(), fn_code_key: family(def.0), mode: LoweringMode::Normal });
            (arena.sym(key), def)
        });
        let file = prog.def(leaf_def).file;
        // The host has inlined the leaf. Its entry wrapper is the only mark.
        #[cfg(target_arch = "aarch64")]
        let code = [0x40, 0x05, 0x80, 0xd2, 0xc0, 0x03, 0x5f, 0xd6];
        #[cfg(target_arch = "x86_64")]
        let code = [0xb8, 42, 0, 0, 0, 0xc3, 0x90, 0x90];
        let unwind: Vec<u8> = relax_backend::rir::unwind_info_words(&[], &[], &[], 0).into_iter().flat_map(u32::to_le_bytes).collect();
        let mut functions = Vec::new();
        for def in [host_def, leaf_def] {
            let mut proof = cert::CertBuilder::new();
            proof.read(cert::ReadKind::OwnLowering, cert::Subject::SelfRef, d(def.0), cert::Fact::Digest(d(def.0)));
            if def == host_def {
                let cx = cert::inline_context();
                proof.read(cert::ReadKind::InlineCopy, cert::Subject::Code(leaf), cx, cert::Fact::Digest(cx));
            }
            let proof = proof.seal(None).unwrap();
            let mut identity = Vec::new();
            Identity { tag: dictionary::CERT, namespace: proof.digest(), payload: &proof.encode() }.encode(&mut identity).unwrap();
            bindings.push(pack::BindingSpec { identity: identity.into(), fn_code_key: Digest32::ZERO, mode: LoweringMode::Normal });
            let mut record = fn_record(&code, family(def.0), proof.digest(), verdict(TierRank::O1));
            if cfg!(target_arch = "aarch64") { record.target_arch = relax_pool_wire::record::TargetArch::Aarch64; }
            record.unwind = &unwind;
            record.object_id = record.digest(&pack::WireSha).unwrap();
            functions.push(pack::FnCandidate { record, dep_summary_digest: proof.summary_digest() });
        }
        let checkout = crate::run::desktop_pool_tests::Checkout::new();
        let path = crate::run::desktop_pool_root(checkout.path(), true).unwrap();
        let pool = crate::store::desktop_pool(&path).unwrap();
        let pack::AppChange::Install { recipe, .. } = install(1, &[0, 1], 1, &[]) else { unreachable!() };
        let batch = pack::MergeBatch { functions, data: vec![], apps: vec![pack::AppChange::Install { recipe, bindings }] };
        let source = SourceFence { sequence: pool.source_sequence(), seal: seal(1).source_seal };
        let write = PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel };
        let publication = pool.publish_promotion(write, &batch, &mut |_, row| Ok(batch.functions.iter().any(|f| f.record.object_id == row.object_id)), &Default::default());
        let PublishOutcome::Committed(published) = publication else { panic!("{publication:?}") };
        let stop = Arc::new(AtomicBool::new(true));
        let request = PoolLinkRequest { session: &session, seal: seal(1), source, current: Arc::new(std::sync::RwLock::new(source)),
            dispatch_abi: d(3), routes_allocator: false, host: &PoolHost::default(),
            facts: &Facts, callbacks: &[host], workers: 1, cancel: &*stop, slabs: None };
        let link = || jit::pool_startup(PoolBackendMode::selected(), &*pool, &request);
        assert!(matches!(link(), Err(PoolLinkError::Cancelled)));
        stop.store(false, Release);
        let launch = pool_bind::Launch { index: published.selector.current, seal: request.seal, source, root,
            revision: ident::CrateRevId(source.seal), dispatch_abi: request.dispatch_abi, routes_allocator: false, ctors: vec![], main: host, lang: None };
        // A cancelled startup must leave the next session able to take its
        // first cold call, including through a live entry wrapper.
        {
            use relax_pool_wire::PoolReader;
            let bindings = [(host, host_def, "host"), (leaf, leaf_def, "leaf")].map(|(sym, def, name)| {
                pool_bind::Binding { sym, family: family(def.0), name: name.into(), prepared: true, forward: None }
            });
            let boot = pool_bind::Boot { launch: launch.clone(), current: request.current.clone(), arena,
                lease: Arc::new(pool.pin_generation().unwrap().unwrap()), bindings: bindings.into(),
                sharing: Default::default(), storage: Default::default() };
            let mut cold = Unit::new_code_only(&session, false);
            cold.retired = true;
            jit::pool_demand::freeze(&mut cold, boot, &NeverCancel).unwrap();
            jit::pool_demand::enable(&mut cold, pool.clone(), Arc::new(Facts), 0, Default::default(), stop.clone()).unwrap();
            let entry = cold.entry(1);
            let up = &mut *cold as *mut Unit;
            let addr = up as usize;
            reset(1);
            std::thread::spawn(move || {
                test(0, 0);
                // SAFETY: this test pins the frozen Unit through the join.
                unsafe { jit::call_jit(addr as *mut Unit, entry, 0) }.unwrap_or_else(|e| panic!("{}", e.message));
                // SAFETY: this prepared leaf returns a u64 and has no parameters.
                let callback: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(entry as usize) };
                assert_eq!(unsafe { callback() }, 42);
                test(0, 1);
            }).join().unwrap();
            assert_eq!(jit::pool_demand::stats(&cold.hydrate).unwrap().installs, 1);
            assert!(!cold.hydrate.is_urgent());
            // SAFETY: the cold session has no workers or outstanding calls.
            unsafe { jit::clear_runtime_unit_for_test(up); }
        }
        let leases = crate::cache::pool_io::PoolLayout::new(&path).leases();
        assert_eq!(std::fs::read_dir(&leases).unwrap().count(), 0);
        let linked = link().unwrap().unwrap();
        assert_eq!(linked.callbacks, [linked.main]);
        let mut u = linked.unit;
        jit::pool_demand::enable(&mut u, pool.clone(), Arc::new(Facts), 0, Default::default(), stop.clone()).unwrap();
        let ids = pool_bind::FrontIds { launch, crates: vec![root], defs, anchors, files: Default::default() };
        let entry = u.entry(linked.main);
        use jit::settle_rebuild::{run, Outcome};
        // A pool session only trims idle memory, even before frontend attach.
        assert!(matches!(run(&mut *u, false), Outcome::Done));
        assert!(!u.hydrate.is_ready());
        let stage = Unit::stage_pool_front(&u.hydrate, prog, tcx, 0, vec![], ids).unwrap();
        // SAFETY: this isolated test owns the pinned Unit and its only front.
        unsafe { Unit::attach_pool_front(&mut *u, stage, |_| {}).unwrap(); }
        assert_eq!(u.entry(linked.main), entry);
        reset(1);
        let up = &mut *u as *mut Unit;
        // SAFETY: the Unit stays pinned through the joined worker and edit.
        unsafe { jit::set_runtime_unit(up); }
        // SAFETY: the published entry has this signature in both versions.
        let callback: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(entry as usize) };
        std::thread::spawn(move || {
            test(0, 0);
            let token = inherit();
            assert_ne!(token, 0);
            cancel(token);
            // SAFETY: the host is a synchronized native leaf returning a u64.
            assert_eq!(unsafe { callback() }, 42);
            test(0, 1);
        }).join().unwrap();
        let reach = snapshot(&u);
        assert_eq!(reach.open, [false]);
        for (defs, reached) in [(&[host_def][..], true), (&[leaf_def], true), (&[], false)] {
            let runs = reach.of(defs);
            assert!(runs.tests == [reached] && !runs.unattributed);
        }
        let edit = crate::reload::Edit { file, path: u.prog.file_paths[file as usize].clone(), src: src.replace("42", "43").into_bytes() };
        // SAFETY: the only worker has finished and the runtime is still pinned.
        let out = unsafe { crate::reload::apply(up, vec![edit]) };
        assert_eq!(out.rung, crate::reload::Rung::Patch, "{:?}", out.lines);
        jit::tls_block();
        // SAFETY: same permanent entry and signature after the patch.
        assert_eq!(unsafe { callback() }, 43);
        let mut changed = request.current.write().unwrap();
        assert!(matches!(run(up, false), Outcome::Done));
        changed.sequence += 1;
        drop(changed);
        assert!(matches!(run(up, false), Outcome::Done));
        assert_eq!(u.entry(linked.main), entry);
        // SAFETY: there are no further calls into the Unit.
        unsafe { jit::clear_runtime_unit_for_test(up); }
        drop(u);
        assert_eq!(std::fs::read_dir(leases).unwrap().count(), 0);
    }
}
