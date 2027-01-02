//! Proc-macro host: source-matched linked libraries run natively; other proc-macro crates
//! are compiled by Relax itself, in process.
//!
//! The loader registers the crate graph (`register`). Beside the program's load the host builds
//! a separate "macro world": its own Program (std core/alloc/std, std's `proc_macro`,
//! proc-macro crates and their dependencies), Tcx and JIT Unit. Private CodeDB replay
//! builds just the requested producer's closure when no host already serves it. A call
//! encodes the input tokens (pm.rs `encode`), calls `proc_macro::__relax::bridge` in the world
//! with the macro fn's address, and decodes the output. Functions compile lazily on first call,
//! like any Relax code. The loader can retire the world once expansion finishes.
//!
//! Trust: the process's policy for third-party compile-time code (sandbox.rs `Policy`, chosen by
//! the entry point):
//! - `Policy::Open` (bare `relax`, the dev/test runner for general crates): every proc-macro
//!   crate runs as cargo would run it, `unsafe` and std capabilities included.
//! - `Policy::Sandboxed` (`makepad run`, and the default): a proc-macro root whose dependency
//!   closure holds a third-party package (a registry or git package by its cargo package id,
//!   wherever its sources are stored) runs confined, root and closure: as sandbox twins
//!   (sandbox.rs, the mechanism run-time modules use) in the world's arena, entered through the
//!   data-only bridge. Its code reaches memory of the arena only, and the host only through the
//!   macro domain's entries (`macro_allow`): tokens in and out, the lexer, the invoking crate's
//!   cargo environment, randomness. A file, socket, process, thread, clock or the process
//!   environment is a C function a twin cannot call: the macro fails with that function named,
//!   at its call site. A root whose closure is path packages only (the workspace's, makepad's)
//!   runs as host code; a crate both kinds of root use has both forms. Where the sandbox has no
//!   arena windows (Windows, so far) a confined root's macros fail, saying so: never run as host.
//!   The twins' code goes to the world's disk cache like its other code (keyed by the macro
//!   domain and their base's key; what it holds of the run's sandbox is linked again): a warm
//!   start compiles none of it.
//! The same switch covers build scripts: under `Policy::Sandboxed` the build script of a package
//! whose units hold a third-party package runs confined (relax-front unitgraph.rs
//! `script_confined`, sandbox/script.rs), and its output lines are held to its folders.
//! Every call runs under the hang watchdog.

use crate::cache::{Cache, Mode, pool_desktop::DesktopPool, pool_live, pool_publish::PoolPublisher, pool_runtime};
use crate::macro_reg::{in_world, set_in_world, trace, Entry, REG, STATS};
use crate::native_macros::Producers;
use std::cell::Cell;
use crate::pm::{Span, TokenStream};
use crate::program::*;
use relax_pool_wire::{recipe::AppKey, SourceFence, WireReader};
use std::sync::Arc;

thread_local! {
    static REPLAY: Cell<bool> = const { Cell::new(false) };
    /// the last `relax_pm_parse` result of this thread (the macro copies it right away)
    static PARSE_OUT: Reply = const { Reply::new() };
    /// the last `relax_pm_getenv` result of this thread (the caller copies it right away)
    static ENV_OUT: Reply = const { Reply::new() };
    /// frees this thread's replies when it ends (`reply`)
    static FREE_REPLIES: FreeReplies = const { FreeReplies };
}

/// A reply buffer of this thread for a JIT call that copies the bytes right away: a Vec's raw
/// parts in a Cell, nothing to destroy, so it answers inside any other thread-local's destructor
/// too (a program's `std::env::var` at its thread's end).
struct Reply(std::cell::Cell<(*mut u8, usize)>);

impl Reply {
    const fn new() -> Self {
        Reply(std::cell::Cell::new((std::ptr::null_mut(), 0)))
    }
    fn take(&self) -> Vec<u8> {
        match self.0.replace((std::ptr::null_mut(), 0)) {
            (_, 0) => Vec::new(),
            (p, cap) => unsafe { Vec::from_raw_parts(p, 0, cap) },
        }
    }
}

struct FreeReplies;

impl Drop for FreeReplies {
    fn drop(&mut self) {
        drop(PARSE_OUT.with(Reply::take));
        drop(ENV_OUT.with(Reply::take));
    }
}

/// `bytes` become this thread's reply `slot` (valid until its next reply): (start, length). The
/// reply is freed at the thread's end; one made after that (by a destructor that runs later) is
/// left to the process.
fn reply(slot: &'static makepad_thread_local::LocalKey<Reply>, bytes: Vec<u8>) -> (*const u8, usize) {
    let _ = FREE_REPLIES.try_with(|_| ());
    slot.with(|r| {
        drop(r.take());
        let mut b = std::mem::ManuallyDrop::new(bytes);
        r.0.set((b.as_mut_ptr(), b.capacity()));
        (b.as_ptr(), b.len())
    })
}

/// `"..".parse::<TokenStream>()` inside JIT-run macro code (Relax's std proc_macro FromStr):
/// Relax's lexer, the stream in the bridge encoding in a buffer of this thread (valid until its
/// next call). 0: lexed; 1: not valid tokens.
pub extern "C" fn relax_pm_parse(src: *const u8, len: usize, out: *mut *const u8, out_len: *mut usize) -> i32 {
    let s = unsafe { std::slice::from_raw_parts(src, len) };
    let Ok(s) = std::str::from_utf8(s) else { return 1 };
    let Some(ts) = crate::builtins::lex_stream(s) else { return 1 };
    let (p, n) = reply(&PARSE_OUT, crate::pm::encode(Span::DUMMY, &ts));
    unsafe {
        *out = p;
        *out_len = n;
    }
    0
}

/// The late input noted for a crate whose macro ran as host code: it may have read more than its
/// crate's late inputs name. Its content is always UNTRACKED_MARK.
pub(crate) const UNTRACKED_CALL: &str = "untracked-proc-macro";
pub(crate) const UNTRACKED_MARK: &[u8] = &[0xff];

/// A JIT proc macro sees the invoking crate's cargo variables first. For an open macro,
/// record the program environment fallback too. Ordinary program calls pass through to std.
/// 0: found (`out` and `out_len` set); 1: let std handle the lookup.
pub extern "C" fn relax_pm_getenv(key: *const u8, len: usize, out: *mut *const u8, out_len: *mut usize) -> i32 {
    let s = unsafe { std::slice::from_raw_parts(key, len) };
    let Ok(s) = std::str::from_utf8(s) else { return 1 };
    let bytes = if let Some(val) = crate::macro_reg::call_krate_env(s) {
        val.into_bytes()
    } else {
        let Some(env) = crate::macro_reg::current_call_env() else { return 1 };
        if s.contains('\0') { return 1; }
        let value = relax_base::progenv::program_var_os(s.as_ref());
        let bytes = value.map(|v| v.into_encoded_bytes());
        crate::crates::note_late_input_in(Some(&env), env.name(), crate::sip::LATE_ENV, s, bytes.as_deref());
        let Some(bytes) = bytes else { return 1 };
        bytes
    };
    let (p, n) = reply(&ENV_OUT, bytes);
    unsafe {
        *out = p;
        *out_len = n;
    }
    0
}

/// The JIT macro world as the front end's macro runner (macro_reg.rs).
struct JitRunner;

impl crate::macro_reg::MacroRunner for JitRunner {
    fn native(&self, entry: &Entry) -> bool { crate::native_macros::find(entry).is_ok_and(|n| n.is_some()) }
    fn declaration_surface(&self, entry: &Entry) -> bool {
        crate::native_macros::find(entry).is_ok_and(|n| n.is_some_and(|native| native.declaration.is_some()))
    }
    fn declare(&self, sess: &std::sync::Arc<crate::Session>, entry: &Entry,
        attr: Option<&TokenStream>, input: &TokenStream, span: Span) -> Result<TokenStream, String> {
        let native = crate::native_macros::find(entry)?.ok_or("macro declaration source does not match")?;
        let _profile = crate::load_profile::span(sess.runtime.profile, "macro-declaration", &entry.fname);
        native.declarations(attr, input, span)
    }
    fn reusable(&self, entry: &Entry) -> bool { crate::native_macros::find(entry).is_ok_and(|n| n.is_some()) }
    fn registered(&self, _sess: &std::sync::Arc<crate::Session>) -> Result<(), String> {
        crate::native_macros::prepare()
    }
    fn prewarm(&self, sess: &std::sync::Arc<crate::Session>) -> Result<(), String> {
        crate::native_macros::verdict()?;
        prewarm(sess)
    }
    fn call(&self, sess: &std::sync::Arc<crate::Session>, entry: &Entry, input: &TokenStream, call_span: Span) -> Result<TokenStream, String> {
        if let Some(native) = crate::native_macros::find(entry)? {
            let _profile = crate::load_profile::span(sess.runtime.profile, "macro-native", &entry.fname);
            return native.call(None, input, call_span);
        }
        call(sess, entry, None, input, call_span)
    }
    fn call_attr(&self, sess: &std::sync::Arc<crate::Session>, entry: &Entry, attr: &TokenStream, item: &TokenStream, call_span: Span) -> Result<TokenStream, String> {
        if let Some(native) = crate::native_macros::find(entry)? {
            let _profile = crate::load_profile::span(sess.runtime.profile, "macro-native", &entry.fname);
            return native.call(Some(attr), item, call_span);
        }
        call(sess, entry, Some(attr), item, call_span)
    }
}

static JIT_RUNNER: JitRunner = JitRunner;

/// Makes the front end run proc macros in the JIT macro world (every Relax entry point calls
/// it before loading a crate graph).
pub fn install() {
    crate::macro_reg::set_runner(&JIT_RUNNER);
}

/// The sessions of the replays that parse on workers now (`ReplayScope::load`). Each is that
/// load's own copy, so no other parse of the process carries it.
static REPLAYS: relax_session::sync::Mutex<Vec<std::sync::Arc<crate::Session>>> = relax_session::sync::Mutex::new(Vec::new());

/// Whether a macro called with `sess` belongs to a replay: this thread's, or the load it parses for.
fn replaying(sess: &std::sync::Arc<crate::Session>) -> bool {
    REPLAY.with(Cell::get) || REPLAYS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|s| std::sync::Arc::ptr_eq(s, sess))
}

/// One private collection of the sealed generation. Reuse the registered runner and its sandbox
/// policy, without replacing the registry. What interns types stays on this thread: parallel impl
/// heads race for the numbers, and a resumed front must repeat them.
#[must_use]
pub(crate) struct ReplayScope {
    producers: Producers,
    previous: bool,
    _single: SingleLoad,
    _thread: std::marker::PhantomData<*mut ()>,
}

impl ReplayScope {
    pub(crate) fn enter() -> Self {
        Self { producers: Producers::capture(), previous: REPLAY.with(|s| s.replace(true)),
            _single: SingleLoad::when(true), _thread: std::marker::PhantomData }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.producers.matches(&Producers::capture()) { return Ok(()); }
        Err("proc macro registration changed during replay".into())
    }

    /// Until the guard drops, this thread's loads may use parse workers. Definitions and symbols are
    /// numbered by the loader, in file order, whatever the workers finish first. The crates take the
    /// guard's session: a macro call brings its crate's along, which tells the runner on any thread
    /// that the call is this replay's. Not on the owner: a worker's expansion may wait for it.
    pub(crate) fn load(&self, session: &std::sync::Arc<crate::Session>) -> ReplayLoad<'_> {
        if crate::owner::is_owner() { return ReplayLoad { session: session.clone(), single: None, _scope: self }; }
        let session = crate::zone_alloc::kept_with(|| {
            let own = std::sync::Arc::new(crate::Session { options: session.options.clone(), runtime: session.runtime.clone() });
            REPLAYS.lock().unwrap_or_else(|e| e.into_inner()).push(own.clone());
            own
        });
        let single = self._single.0.map(|before| crate::preload::SINGLE.with(|s| s.replace(before)));
        ReplayLoad { session, single, _scope: self }
    }
}

/// See `ReplayScope::load`.
#[must_use]
pub(crate) struct ReplayLoad<'a> {
    session: std::sync::Arc<crate::Session>,
    /// None: on the owner, where nothing changes.
    single: Option<bool>,
    _scope: &'a ReplayScope,
}

impl ReplayLoad<'_> {
    pub(crate) fn session(&self) -> &std::sync::Arc<crate::Session> { &self.session }
}

impl Drop for ReplayLoad<'_> {
    fn drop(&mut self) {
        let Some(single) = self.single else { return };
        crate::preload::SINGLE.with(|s| s.set(single));
        REPLAYS.lock().unwrap_or_else(|e| e.into_inner()).retain(|s| !std::sync::Arc::ptr_eq(s, &self.session));
    }
}

impl Drop for ReplayScope {
    fn drop(&mut self) { REPLAY.with(|s| s.set(self.previous)); }
}


/// A world has no application image. Only relocatable function records and
/// their referenced data go through the checkout's normal generation commit.
struct WorldPool {
    publisher: Arc<PoolPublisher<DesktopPool>>,
    key: AppKey,
    source: SourceFence,
}

impl WorldPool {
    fn open(u: &crate::jit::Unit, mode: Mode, pending: Option<crate::cache::PendingDigests>) -> Result<(Cache, Option<Self>), String> {
        let root = crate::run::desktop_pool_root(&crate::dirs::workspace_dir(), mode == Mode::On).map_err(|e| e.to_string())?;
        let mut cache = Cache::open_pool_from(crate::cache::OpenFrom::of(u), mode, pending)?;
        let opts = &u.prog.session.options;
        let mut key = pool_runtime::embedded_key("relax-proc-macro", opts);
        let view = cache.pool_view();
        let env = pool_live::store_env(view, pool_runtime::host_abi_flags(opts));
        // Stores may borrow another app's code with the same environment. Seal
        // the environment itself to the entire host graph, including private
        // source edits that leave a crate's public interface unchanged.
        let mut graph = Vec::new();
        let mut names = Vec::new();
        let mut nodes = std::collections::HashMap::new();
        for (i, c) in u.prog.crates.iter().enumerate() {
            let k = view.crate_keys(i as u32).ok_or("missing macro crate keys")?;
            names.extend_from_slice(k.name.as_bytes());
            names.push(0);
            for h in [k.fingerprint, k.interface, k.late_view, c.node().unwrap_or_default(), c.env().map_or(0, |e| e.digest())] {
                graph.extend_from_slice(&h.to_le_bytes());
            }
            if nodes.insert(k.name.to_string(), c.node()).is_some() {
                return Err("ambiguous proc-macro ledger crate".into());
            }
        }
        // A producer stage and the world that consumes it must not replace
        // each other's store. Source edits still replace the same profile.
        key.profile_digest = crate::cache::pool_cert::key_of(b"relax-proc-macro-profile-v1", &[&key.profile_digest.0, &names]);
        let seal = crate::cache::pool_cert::key_of(b"relax-proc-macro-world-v1", &[&env.0, &key.target_triple_digest.0, &graph]);
        let ledger = Self::ledger(nodes);
        let (stores, writer) = if mode == Mode::On {
            let publisher = crate::store::desktop_pool(&root)?;
            let source = SourceFence { sequence: publisher.source_sequence(), seal };
            let stores = pool_live::Stores::open(publisher.clone(), key, seal, ledger, |p, lease, files| p.detach(lease, files));
            (stores, Some(Self { publisher, key, source }))
        } else {
            let pool = Arc::new(DesktopPool::open(&root, mode)?.reading(key));
            (pool_live::Stores::open(pool, key, seal, ledger, |p, lease, files| p.detach(lease, files)), None)
        };
        cache.attach_stores(stores.unwrap_or_else(|e| {
            if crate::preload::trace() { eprintln!("boot-trace: macro world pool read: {e}"); }
            None
        }));
        Ok((cache, writer))
    }

    /// The fresh parse has already read its inputs. Only accept code whose
    /// complete ledger it witnessed, without reopening paths from a store.
    fn ledger(nodes: std::collections::HashMap<String, Option<u128>>) -> pool_live::LedgerCheck {
        let reads = crate::sip::late_inputs();
        let by_node = crate::sip::node_late_inputs();
        Arc::new(move |bytes| {
            let mut r = WireReader::new(bytes);
            let string = |r: &mut WireReader<'_>| {
                let n = r.u32().ok()? as usize;
                Some(std::str::from_utf8(r.take(n).ok()?).ok()?.to_string())
            };
            for _ in 0..r.u32().ok()? {
                let row = (string(&mut r)?, r.u8().ok()?, string(&mut r)?, u128::from_le_bytes(r.array().ok()?));
                if !matches!(crate::sip::late_base(row.1), crate::sip::LATE_FILE | crate::sip::LATE_ENV | crate::sip::LATE_CONFIG_ENV)
                    || reads.binary_search(&row).is_err() { return Some(false); }
                if let Some(node) = nodes.get(&row.0)? {
                    if by_node.binary_search(&(*node, row.1, row.2, row.3)).is_err() { return Some(false); }
                }
            }
            Some(true)
        })
    }

    fn publish(&self, (batch, index): (pool_live::LiveBatch, u32)) {
        use crate::cache::pool_publish::{PublishOutcome, PublishRequest};
        if batch.is_empty() { return; }
        let change = pool_live::LiveChange::new(self.key, self.source.seal, index == 0, &batch);
        let request = PublishRequest { source: self.source, overlay_gen: 0, attempts: 16, cancel: &relax_pool_wire::NeverCancel };
        match self.publisher.publish_live(request, &change) {
            PublishOutcome::Committed(_) => {}
            other => if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
                eprintln!("relax pool: proc-macro world write: {other:?}");
            }
        }
    }
}

/// The full host and its producer stages can be shared by parse workers.
/// Code compiles on the owner thread, the tables have their own locks.
struct World {
    producers: Producers,
    /// Owned until the last expansion releases the world.
    u: *mut crate::jit::Unit,
    pool: Option<WorldPool>,
    bridge: u64,
    /// unit index -> crate index in the world
    crate_of: Vec<u32>,
    entries: relax_session::sync::Mutex<Vec<((usize, String), u64)>>,
    /// macro fns whose code does not compile: (unit, fn) -> the error (deterministic, not retried)
    broken: relax_session::sync::Mutex<Vec<((usize, String), String)>>,
    /// unit -> its macros run confined (Policy::Sandboxed, a third-party package in its closure)
    confined: Vec<bool>,
    /// the confined macros' arena and the bridge's twin, or why there is none (no arena windows
    /// on this platform): every confined macro reports it
    sandbox: Result<(std::sync::Arc<crate::sandbox::Arena>, u64), String>,
    /// unit -> why its crate is not in the world: it did not load, or a crate it builds on did not
    /// (its macros report that; every other crate's macros work)
    failed: Vec<Option<String>>,
}

impl Drop for World {
    fn drop(&mut self) {
        // the last holder is gone (free_world): park compile jobs off the unit, then drop it
        let mut u;
        unsafe {
            if let Ok((a, _)) = &self.sandbox {
                // (no call is inside: the window's pages go, its addresses stay taken)
                crate::sandbox::free_arena(&*self.u, a);
            }
            crate::jit::retire_unit(self.u);
            u = Box::from_raw(self.u);
        }
        // retire_unit encoded the last records on the owner. Free the unit
        // before publishing them on the retiring thread.
        let Some(cache) = u.cache.as_mut() else { return };
        if let Some(pool) = &self.pool {
            if crate::preload::trace() {
                eprintln!("boot-trace: retiring world cache: {} hits, {} misses, {} recorded", cache.stats.hits, cache.stats.misses, cache.stats.recorded);
            }
            let batch = cache.take_live();
            drop(u);
            pool.publish(batch);
        } else if let Some(spill) = cache.spill_take() {
            if let Err(e) = spill.write() {
                if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("relax cache: the retired proc-macro world's write: {e}");
                }
            }
        }
    }
}

unsafe impl Send for World {}
unsafe impl Sync for World {}


/// boot trace: [world build start, world ready, first expansion asked, first call returned,
/// waits for the world, their summed wait] (f64 ms bits)
static TL: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

fn tl_set_once(i: usize, v: f64) {
    let _ = TL[i].compare_exchange(0, v.to_bits(), std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed);
}

fn tl_add(i: usize, v: f64) {
    TL[i].update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |x| (f64::from_bits(x) + v).to_bits());
}

pub fn timeline() -> [f64; 6] {
    let mut o = [0.0; 6];
    for i in 0..6 {
        o[i] = f64::from_bits(TL[i].load(std::sync::atomic::Ordering::Relaxed));
    }
    o
}

pub static PH: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
/// The macro world while it exists: built on first need, freed once the program's files are
/// loaded (free_world: no expansions until a hot reload or a run-time module loads source), then
/// rebuilt on the next need -- from the disk cache, so a rebuild compiles nothing.
static WORLD: relax_session::sync::Mutex<Option<std::sync::Arc<Result<World, String>>>> = relax_session::sync::Mutex::new(None);
/// the stage worlds, in build order: stage k holds the proc-macro crates whose own crates use only
/// macros of stages < k (zbus_macros -> zvariant uses zvariant_derive -> zvariant_utils uses
/// serde_derive: three stages). rustc builds each proc-macro crate after the ones its dependencies
/// use; the stages are that order, one world per layer.
static BOOT_WORLDS: relax_session::sync::Mutex<Vec<std::sync::Arc<Result<World, String>>>> = relax_session::sync::Mutex::new(Vec::new());
/// held while the world is being built: other threads wait for that build
static BUILDING: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

fn world_now() -> Option<std::sync::Arc<Result<World, String>>> {
    WORLD.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn world_for(sess: &std::sync::Arc<crate::Session>, unit: usize) -> Option<std::sync::Arc<Result<World, String>>> {
    if in_world() {
        return None;
    }
    if let Some(w) = world_now() {
        return Some(w);
    }
    if let Some(stage) = stage_for(unit) { return Some(stage); }
    world_inner(sess, false, replaying(sess).then_some(unit))
}

fn stage_for(unit: usize) -> Option<std::sync::Arc<Result<World, String>>> {
    let producers = Producers::capture();
    BOOT_WORLDS.lock().unwrap_or_else(|e| e.into_inner()).iter()
        .find(|bw| bw.as_ref().as_ref().is_ok_and(|w| w.producers.matches(&producers)
            && (w.crate_of.get(unit).copied().unwrap_or(u32::MAX) != u32::MAX || w.failed.get(unit).is_some_and(Option::is_some)))).cloned()
}

// macro_reg::world_builder: this thread holds BUILDING (it builds the world) or parses one of the
// world's crates for it (preload jobs carry the loader's state). Its boot-world loads clear
// IN_WORLD to expand macros, so a macro the boot world lacks must not wait for BUILDING here: that
// wait would be on itself, or on a builder that waits for this parse.

fn world_inner(sess: &std::sync::Arc<crate::Session>, prewarm: bool, requested: Option<usize>) -> Option<std::sync::Arc<Result<World, String>>> {
    if in_world() || crate::macro_reg::world_builder() {
        return None;
    }
    if let Some(w) = world_now() {
        return Some(w);
    }
    let t = std::time::Instant::now();
    // Any non-prewarm caller is a macro expansion on a demand, parse, or loader thread waiting for
    // the world. Even when it wins BUILDING before prewarm starts, its std files must not wait for
    // the program's std load (which may be blocked behind this caller).
    let _wait = (!prewarm).then(crate::program::WorldWait::begin);
    let _b = BUILDING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(stage) = requested.and_then(stage_for) { return Some(stage); }
    if let Some(w) = world_now() {
        tl_add(4, 1.0);
        tl_add(5, t.elapsed().as_secs_f64() * 1e3);
        return Some(w);
    }
    tl_set_once(0, crate::clock::ms_since_start());
    // restored also when build_world panics (the thread may be a pool worker that goes on)
    struct InWorld;
    impl Drop for InWorld {
        fn drop(&mut self) { set_in_world(false); crate::macro_reg::set_world_builder(false); }
    }
    let w = {
        set_in_world(true);
        crate::macro_reg::set_world_builder(true);
        let _in_world = InWorld;
        let _single = SingleLoad::when(single_world_load());
        crate::zone_alloc::compiler_with(|| std::sync::Arc::new(build_world(sess, requested)))
    };
    tl_set_once(1, crate::clock::ms_since_start());
    if requested.is_some() {
        // A producer's closure is only a stage. It must never mask another
        // producer, and only free_world can safely retire an auxiliary Unit.
        if w.is_ok() {
            crate::zone_alloc::compiler_with(|| BOOT_WORLDS.lock().unwrap_or_else(|e| e.into_inner()).push(w.clone()));
        }
        return Some(w);
    }
    *WORLD.lock().unwrap_or_else(|e| e.into_inner()) = Some(w.clone());
    // BUILDING goes before the owner is asked: the owner may be the thread waiting for it (a
    // module loaded at run time on a program request expands its macros there), and it would
    // wait for this build while the build waits in its queue.
    drop(_b);
    // the runtime's unit is the final world's until the program's runs, set on the owner (no
    // owner-path macro call is in flight there): a stage world's call left its unit behind. A
    // world built while the program runs (an expansion of a lazily parsed body) leaves the
    // program's in place (jit.rs adopt_runtime_unit). A macro call that comes first adopts the
    // world's unit itself (jit.rs call_jit_in), and `w` keeps the world alive until this is done.
    if let Ok(world) = w.as_ref() {
        let wu = world.u as usize;
        crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::set_runtime_unit(wu as *mut crate::jit::Unit) });
    }
    tl_add(4, 1.0);
    tl_add(5, t.elapsed().as_secs_f64() * 1e3);
    Some(w)
}

/// Does this world build load its crates on its own thread, with no parse workers? Yes on the
/// owner while the program runs: a worker's expansion with a stage world is then an owner request
/// (`call`), and the owner is the thread that waits in the load for that worker (a live edit's
/// first derive after a warm boot built the world inside the patch's request, and a large app's
/// reload hung with the owner in `Pool::take_ahead`). On the owner a request runs in place, so the
/// loads expand their macros there, as an added crate's do (`modules::add_crates`).
fn single_world_load() -> bool {
    crate::owner::is_owner() && !crate::run::running_unit().is_null()
}

/// Sets the thread's single-thread load (`preload::SINGLE`) while it lives, then restores it.
pub(crate) struct SingleLoad(Option<bool>);
impl SingleLoad {
    pub(crate) fn when(single: bool) -> Self {
        Self(single.then(|| crate::preload::SINGLE.with(|s| s.replace(true))))
    }
}
impl Drop for SingleLoad {
    fn drop(&mut self) {
        if let Some(before) = self.0 {
            crate::preload::SINGLE.with(|s| s.set(before));
        }
    }
}

/// After the program's files are loaded: the macro world goes (its Program, type context and
/// JIT unit: ~120 MB for makepad's macro crates). Its compiled code is in the disk cache, so a
/// later need (hot reload, a run-time module) rebuilds it without compiling. Compile jobs are
/// parked while the unit goes (a speculative worker may still hold the world's unit).
/// free_world drops the macro world when no macro call holds it; true when it went.
/// Is the proc-macro world alive (an auxiliary unit)?
pub fn world_alive() -> bool {
    WORLD.lock().map(|g| g.is_some()).unwrap_or(true) || BOOT_WORLDS.lock().map(|g| !g.is_empty()).unwrap_or(true)
}

pub fn free_world() -> bool {
    // A build in flight keeps the stage worlds until it is done: the final world's crates that use
    // a stage's macros expand them there (world_for), and nothing else holds a stage. The load
    // does not wait for every thread that can start a build (a demand plan's discovery runs a
    // hosted item macro on its own thread): a warm load that parsed one file ended while that
    // build went on, the stages went here, and every derive of the world's own crates failed
    // ("a proc macro used while the macro world itself is being built": 85 errors of a check).
    // The worlds stay for a later free. BUILDING is held only while they are taken: dropping
    // one retires its unit, which parks every compile job, and a thread that waits for BUILDING
    // must not wait behind that.
    let (bw, w) = {
        let _building = match BUILDING.try_lock() {
            Ok(held) => held,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        let bw: Vec<_> = {
            let mut g = BOOT_WORLDS.lock().unwrap_or_else(|e| e.into_inner());
            let (free, keep): (Vec<_>, Vec<_>) = g.drain(..).partition(|w| std::sync::Arc::strong_count(w) == 1);
            *g = keep;
            free
        };
        let w = {
            let mut g = WORLD.lock().unwrap_or_else(|e| e.into_inner());
            // Only the caller retires the world's unit (retire_unit parks every compile job): a macro
            // call still in flight keeps it for a later free. Dropped by whichever call finished last,
            // the retire would run on an arbitrary thread -- a parse worker or script thread whose
            // loader holds a compile job and waits for it, so the park would wait forever. Nobody
            // clones it without this lock: a count of 1 here stays 1.
            match g.as_ref() {
                Some(w) if std::sync::Arc::strong_count(w) == 1 => g.take(),
                _ => None,
            }
        };
        (bw, w)
    };
    drop(bw);
    let Some(w) = w else { return false };
    if crate::preload::trace() {
        eprintln!("boot-trace: macro world freed");
    }
    drop(w);
    true
}

/// The parser handles valid optimization hints and contracts itself (builtins::attr_macro_at).
/// An invalid hint still reaches the host on demand for the producer's diagnostic.
fn parser_attribute(reg: &crate::macro_reg::Reg, entry: &Entry) -> bool {
    entry.kind == crate::macro_reg::Kind::Attr
        && reg.units.get(entry.unit).is_some_and(|u| u.name == "relax_attr")
        && (entry.fname == "relax" || relax_base::effects::is_effect_attr(&entry.fname)
            || relax_base::contracts::is_contract_attr(&entry.fname))
}

/// Starts building the world on its own thread when the graph has proc macros the JIT host
/// runs (none linked for them): it is ready, or nearly, when the first file needs it. Only for
/// a load that parses (run.rs); a warm restore builds it on the first expansion instead.
fn prewarm(sess: &std::sync::Arc<crate::Session>) -> Result<(), String> {
    let entries = REG.with(|r| r.borrow().as_ref().map(|reg|
        reg.derives.iter().chain(&reg.macros).filter(|(_, e)| !parser_attribute(reg, e))
            .map(|(_, e)| e.clone()).collect::<Vec<_>>()
    ).unwrap_or_default());
    let mut hosted = false;
    for entry in entries { hosted |= crate::native_macros::find(&entry)?.is_none(); }
    if hosted && world_now().is_none() && !in_world() && !crate::macro_reg::world_builder() && !replaying(sess) {
        let _k = crate::zone_alloc::kept();
        let sess = sess.clone();
        let source = crate::vfs::source();
        let reads = crate::vfs::read_snapshot();
        if let Err(e) = crate::run_threads::spawn_sized("run-pm-world", 64 << 20, move || {
            let _z = crate::zone_alloc::compiler_thread();
            let _source = source.map(crate::vfs::bind_source);
            let _reads = reads.as_ref().map(|r| r.bind());
            let _ = world_inner(&sess, true, None);
        }) {
            eprintln!("relax: starting the proc-macro worker failed ({e}), building on demand");
        }
    }
    Ok(())
}



/// The confined macros' domain (sandbox.rs `Domain`). No fuel: the world's arena sets no budget,
/// and a macro that never returns is the hang watchdog's (`watch_begin`). The clean-up always:
/// the macro world's code never tiers up, so no O3 pass does it later.
const MACRO_DOMAIN: crate::sandbox::Domain = crate::sandbox::Domain { name: "proc-macro", allow: macro_allow, fuel: false, clean_up: true };

/// The macro domain's own entries (sandbox.rs `Allow`): what a confined macro reaches of the
/// host beyond memory, math and formatting.
fn macro_allow(name: &str) -> Option<Option<(&'static str, u64)>> {
    Some(match name {
        "relax_pm_parse" => Some(("sb_pm_parse", sb_pm_parse as *const () as u64)),
        "relax_pm_getenv" => Some(("sb_pm_getenv", sb_pm_getenv as *const () as u64)),
        // the process environment is not the macro's: `std::env::var` answers from the invoking
        // crate's cargo environment (relax_pm_getenv) or not at all
        "getenv" => Some(("sb_no_getenv", sb_no_getenv as *const () as u64)),
        _ => return None,
    })
}

/// `relax_pm_parse` for a confined macro: the source read from its arena, the encoded stream
/// handed to it there (sandbox::give).
extern "C" fn sb_pm_parse(src: u64, len: u64, out: u64, out_len: u64) -> i32 {
    let src = crate::sandbox::arena_ptr(src, len);
    let (out, out_len) = (crate::sandbox::arena_ptr(out, 8), crate::sandbox::arena_ptr(out_len, 8));
    if src == 0 || out == 0 || out_len == 0 {
        return 1;
    }
    let s = unsafe { std::slice::from_raw_parts(src as *const u8, len as usize) };
    let Ok(s) = std::str::from_utf8(s) else { return 1 };
    let Some(ts) = crate::builtins::lex_stream(s) else { return 1 };
    let b = crate::pm::encode(Span::DUMMY, &ts);
    let p = crate::sandbox::give(&b);
    if p == 0 {
        return 1;
    }
    unsafe {
        *(out as *mut u64) = p;
        *(out_len as *mut u64) = b.len() as u64;
    }
    0
}

/// `relax_pm_getenv` for a confined macro: the invoking crate's cargo environment only.
extern "C" fn sb_pm_getenv(key: u64, len: u64, out: u64, out_len: u64) -> i32 {
    let key = crate::sandbox::arena_ptr(key, len);
    let (out, out_len) = (crate::sandbox::arena_ptr(out, 8), crate::sandbox::arena_ptr(out_len, 8));
    if key == 0 || out == 0 || out_len == 0 {
        return 1;
    }
    let k = unsafe { std::slice::from_raw_parts(key as *const u8, len as usize) };
    let Ok(k) = std::str::from_utf8(k) else { return 1 };
    let Some(val) = crate::macro_reg::call_krate_env(k) else { return 1 };
    let p = crate::sandbox::give(val.as_bytes());
    if p == 0 {
        return 1;
    }
    unsafe {
        *(out as *mut u64) = p;
        *(out_len as *mut u64) = val.len() as u64;
    }
    0
}

extern "C" fn sb_no_getenv(_name: u64) -> u64 {
    0
}

/// Stage worlds and retries all use one snapshot of the registered graph. Edges in
/// UnitInfo index the whole registry, even when only a subset is needed in this stage.
struct HostGraph<'a> {
    units: &'a [crate::macro_reg::UnitInfo],
    producers: Producers,
    cfgs: Vec<crate::cfg::CfgSet>,
    envs: Vec<std::sync::Arc<crate::crates::CrateEnv>>,
}

/// CodeDB must use the same host cfgs and node identities as expansion.
pub(crate) fn host_envs(sess: &std::sync::Arc<crate::Session>, units: &[crate::macro_reg::UnitInfo])
    -> Result<Vec<std::sync::Arc<crate::crates::CrateEnv>>, String> {
    Ok(HostGraph::new(sess, units, Producers::capture())?.envs)
}

impl<'a> HostGraph<'a> {
    fn new(sess: &std::sync::Arc<crate::Session>, units: &'a [crate::macro_reg::UnitInfo], producers: Producers) -> Result<Self, String> {
        let cfgs: Vec<_> = units.iter().map(|u| {
            let mut cfg = crate::cfg::CfgSet::machine(sess, &u.features);
            cfg.set.push("relax".to_string());
            cfg.set.extend(u.cfgs.iter().map(|c| c.replace('"', "")));
            cfg
        }).collect();
        let nodes: Vec<_> = units.iter().zip(&cfgs).map(|(u, cfg)| u.host_node(&cfg.set)).collect();
        let envs = crate::crates::crate_envs(&nodes, &crate::crates::config_env())?;
        Ok(Self { units, producers, cfgs, envs })
    }

    /// Only hosted proc-macro roots and their dependencies need a JIT world.
    fn needed(&self, requested: Option<usize>) -> Result<Vec<bool>, String> {
        let mut need = vec![false; self.units.len()];
        let mut stack: Vec<usize> = (0..self.units.len()).filter(|&i| requested.is_none_or(|root| root == i)
            && self.units[i].proc_macro && !crate::native_macros::required(&self.units[i].name)).collect();
        if requested.is_some() && stack.is_empty() { return Err("unavailable proc macro producer".into()); }
        while let Some(i) = stack.pop() {
            if need[i] { continue; }
            need[i] = true;
            stack.extend(self.units[i].deps.iter().map(|&(d, _)| d));
        }
        Ok(need)
    }

    /// Keep the loader's numbering, including a dependency registered after its consumer.
    /// Preload uses the same order so it can start scanning producers alongside std.
    fn load_order(&self, need: &[bool], mut preload: Option<&mut Vec<crate::preload::PreCrate>>) -> Vec<usize> {
        let mut order = Vec::new();
        let mut index = vec![usize::MAX; self.units.len()];
        let std = preload.as_ref().map_or(0, |p| p.len());
        loop {
            let before = order.len();
            for (i, u) in self.units.iter().enumerate() {
                if !need[i] || index[i] != usize::MAX || u.deps.iter().any(|&(d, _)| need[d] && index[d] == usize::MAX) {
                    continue;
                }
                index[i] = std + order.len();
                order.push(i);
                if let Some(pre) = preload.as_mut() {
                    let mut image_deps: Vec<_> = (0..std).collect();
                    let mut deps = vec![("proc_macro".to_string(), "proc_macro".to_string())];
                    let mut dep_pairs = Vec::new();
                    for (d, alias) in &u.deps {
                        if need[*d] {
                            image_deps.push(index[*d]);
                            let pair = (alias.clone(), self.units[*d].name.clone());
                            deps.push(pair.clone());
                            dep_pairs.push(pair);
                        }
                    }
                    let image_dep_names = pre[..std].iter().map(|c| (c.name.clone(), c.name.clone())).chain(dep_pairs).collect();
                    pre.push(crate::preload::PreCrate { name: u.name.clone(), root: u.src_path.clone(),
                        edition: u.edition, cfg: self.cfgs[i].clone(), deps, proc_macro: u.proc_macro, is_bin: false,
                        harness: u.harness, image_deps, image_dep_names });
                }
            }
            if order.len() == before { return order; }
        }
    }

    fn register(&self, prog: &mut Program, need: &[bool], std_pre: &[crate::preload::PreCrate]) -> Result<(), String> {
        let mut keys: std::collections::HashSet<_> = std_pre.iter().map(|c| c.key()).collect();
        for (i, u) in self.units.iter().enumerate().filter(|(i, _)| need[*i]) {
            let key = crate::preload::crate_key(&u.name, &u.src_path, &self.cfgs[i]);
            if !keys.insert(key.clone()) {
                return Err(format!("ambiguous proc-macro preload key for crate `{}`", u.name));
            }
            crate::sip::note_auxiliary_node(self.envs[i].node());
            prog.set_crate_env(key, self.envs[i].clone());
        }
        Ok(())
    }
}

fn build_world(sess: &std::sync::Arc<crate::Session>, requested: Option<usize>) -> Result<World, String> {
    let _mem = crate::memstat::tag(crate::memstat::Tag::PmHost);
    // Never tag a snapshot with a newer registration that raced its clone.
    let producers = Producers::capture();
    let reg = REG.with(|r| r.borrow().as_ref().map(|r| (r.units.clone(), r.std_dir.clone())));
    let (units, std_dir) = reg.ok_or("no crate graph registered")?;
    let graph = HostGraph::new(sess, &units, producers)?;
    let mut need = graph.needed(requested)?;
    // the sysroot's proc_macro unit (run.rs with_sysroot_proc_macro, for proc-macro2 and the
    // like) is the world's own proc_macro crate, in every world crate's deps already: a second
    // crate on that file would give its closures two versions of one file
    let pm_root = crate::vfs::normalize_path(&format!("{}/proc_macro/lib.rs", std_dir));
    for i in 0..units.len() {
        if units[i].name == "proc_macro" && crate::vfs::normalize_path(&units[i].src_path) == pm_root {
            need[i] = false;
        }
    }
    // Policy::Sandboxed: a root whose closure holds a third-party package runs confined, root
    // and closure; any other root runs as host code, its closure too (a crate both use has both)
    let mut confined = vec![false; units.len()];
    let mut host = vec![false; units.len()];
    for root in (0..units.len()).filter(|&i| need[i] && units[i].proc_macro) {
        let mut closure = vec![false; units.len()];
        let mut st = vec![root];
        while let Some(i) = st.pop() {
            if closure[i] || !need[i] {
                continue;
            }
            closure[i] = true;
            st.extend(units[i].deps.iter().map(|&(d, _)| d));
        }
        let confine = crate::sandbox::policy() == crate::sandbox::Policy::Sandboxed && (0..units.len()).any(|i| closure[i] && units[i].registry);
        for i in (0..units.len()).filter(|&i| closure[i]) {
            if confine { confined[i] = true } else { host[i] = true }
        }
    }
    let mut boot_root = vec![false; units.len()];
    for i in 0..units.len() {
        if need[i] {
            for &(d, _) in &units[i].deps {
                if units[d].proc_macro && !crate::native_macros::required(&units[d].name) && need[d] {
                    boot_root[d] = true;
                }
            }
        }
    }
    let mut uses_boot = vec![false; units.len()];
    if boot_root.iter().any(|&b| b) {
        let mut progress = true;
        while progress {
            progress = false;
            for i in 0..units.len() {
                if need[i] && !uses_boot[i] && units[i].deps.iter().any(|&(d, _)| boot_root[d] || uses_boot[d]) {
                    uses_boot[i] = true;
                    progress = true;
                }
            }
        }
        // stage worlds: each round takes the proc-macro roots whose dependency closure uses only
        // macros of earlier stages (or none); its crates that use those get them from the stages
        let n = units.len();
        let closure = |p: usize| {
            let mut c = vec![false; n];
            let mut st = vec![p];
            while let Some(i) = st.pop() {
                if c[i] || !need[i] { continue; }
                c[i] = true;
                st.extend(units[i].deps.iter().map(|&(d, _)| d));
            }
            c
        };
        let mut have = vec![false; n];
        loop {
            let mut stage_need = vec![false; n];
            let mut fresh = Vec::new();
            for p in (0..n).filter(|&p| boot_root[p] && !have[p]) {
                let c = closure(p);
                let ready = (0..n).filter(|&x| c[x]).all(|x| units[x].deps.iter().all(|&(d, _)| d == x || !boot_root[d] || have[d] || d == p));
                if ready {
                    for x in (0..n).filter(|&x| c[x]) { stage_need[x] = true; }
                    fresh.push(p);
                }
            }
            if fresh.is_empty() { break; }
            let mut stage_uses = vec![false; n];
            let mut progress = true;
            while progress {
                progress = false;
                for i in 0..n {
                    if stage_need[i] && !stage_uses[i] && units[i].deps.iter().any(|&(d, _)| (boot_root[d] && have[d]) || stage_uses[d]) {
                        stage_uses[i] = true;
                        progress = true;
                    }
                }
            }
            let bw = build_world_inner(sess, &graph, &std_dir, &stage_need, &stage_uses, &confined, &host)?;
            BOOT_WORLDS.lock().unwrap_or_else(|e| e.into_inner()).push(std::sync::Arc::new(Ok(bw)));
            for p in fresh { have[p] = true; }
        }
    }
    build_world_inner(sess, &graph, &std_dir, &need, &uses_boot, &confined, &host)
}

/// A world of the `need` crates. rustc builds each proc-macro crate on its own, so one that does
/// not load fails only its own macros and those of the crates built on it (relax issue 199): the
/// world is built again without them, and their macros report why.
fn build_world_inner(sess: &std::sync::Arc<crate::Session>, graph: &HostGraph<'_>, std_dir: &str, need: &[bool], uses_boot: &[bool], confined: &[bool], host_run: &[bool]) -> Result<World, String> {
    let units = graph.units;
    let mut need = need.to_vec();
    let mut failed: Vec<Option<String>> = vec![None; units.len()];
    loop {
        match build_world_once(sess, graph, std_dir, &need, uses_boot, confined, host_run) {
            Ok(mut w) => {
                w.failed = failed;
                return Ok(w);
            }
            Err((Some(i), e)) => {
                need[i] = false;
                failed[i] = Some(e);
                let mut progress = true;
                while progress {
                    progress = false;
                    for j in 0..units.len() {
                        if let Some(&(d, _)) = units[j].deps.iter().find(|&&(d, _)| failed[d].is_some()).filter(|_| need[j]) {
                            need[j] = false;
                            failed[j] = failed[d].clone();
                            progress = true;
                        }
                    }
                }
            }
            Err((None, e)) => return Err(e),
        }
    }
}

/// The world's core, alloc (when this std has it), std and proc_macro under `cfg`, each depending
/// on the ones before it, as the program's std (lib.rs std_pre_crates): one preload, so a crate
/// image's dependency fingerprints are the restored ones.
fn world_std_crates(std_dir: &str, cfg: &crate::cfg::CfgSet) -> Vec<crate::preload::PreCrate> {
    let alloc = format!("{}/alloc/lib.rs", std_dir);
    let mut v: Vec<crate::preload::PreCrate> = [("core", format!("{}/core/lib.rs", std_dir)), ("alloc", alloc.clone()), ("std", format!("{}/std/lib.rs", std_dir)), ("proc_macro", format!("{}/proc_macro/lib.rs", std_dir))]
        .into_iter()
        .filter(|(n, _)| *n != "alloc" || crate::vfs::exists(&alloc))
        .map(|(name, root)| crate::preload::PreCrate { is_bin: false, harness: false, name: name.to_string(), root, edition: 2021, cfg: cfg.clone(), deps: Vec::new(), proc_macro: false, image_deps: Vec::new(), image_dep_names: Vec::new() })
        .collect();
    for i in 0..v.len() {
        v[i].image_dep_names = (0..i).map(|d| (v[d].name.clone(), v[d].name.clone())).collect();
        v[i].image_deps = (0..i).collect();
    }
    v
}

/// One build of the world; a macro crate that does not load is named with the error.
fn build_world_once(sess: &std::sync::Arc<crate::Session>, graph: &HostGraph<'_>, std_dir: &str, need: &[bool], uses_boot: &[bool], confined: &[bool], host_run: &[bool]) -> Result<World, (Option<usize>, String)> {
    let units = graph.units;
    let t0 = std::time::Instant::now();
    let _mem = crate::memstat::tag(crate::memstat::Tag::PmHost);
    let mut prog = crate::program::Program::new(sess);
    // core/alloc/std: the program's own parses (program::SharedParse), not a second copy
    prog.std_from_shared = true;
    // macros run on this machine: its pointer width, whatever the program's target
    prog.ptr_bytes = 8;
    // macros run here: the machine's cfg, never RELAX_CHECK_TARGET's
    let host = |f: &[String]| crate::cfg::CfgSet::machine(sess, f);
    // core, alloc, std and proc_macro from their crate images in the disk cache, validated like
    // the program's (each input file's hash; a world's graph certificate stats them), else the
    // program's parses or the world's own, recorded for the next world. A world built after a
    // collected restore (a live session's first edit that expands) parsed all of std again.
    let replay = replaying(sess);
    let images = if replay { None } else { crate::cache::FrontImages::open_world(&sess.options) };
    prog.record_front = images.is_some();
    prog.front_sink = images.as_ref().and_then(|i| i.sink());
    let mut std_pre = world_std_crates(std_dir, &host(&[]));
    graph.register(&mut prog, need, &std_pre).map_err(|e| (None, e))?;
    let mut crates: Vec<(String, String)> = std_pre.iter().map(|c| (c.name.clone(), c.root.clone())).collect();
    // A stage consumer changes IN_WORLD at load time. Keep its separate preload so
    // prescans and early parses cannot inherit another crate's expansion policy.
    // Otherwise preload all needed macro crates alongside std in both LegacyV1 and PoolV2
    // so warm worlds restore macro crates directly from their front images.
    let pooled = !replay && crate::cache::PoolBackendMode::selected() == crate::cache::PoolBackendMode::PoolV2;
    let together = !uses_boot.iter().any(|&b| b);
    let order = graph.load_order(need, together.then_some(&mut std_pre));
    prog.preload_images_eager(std_pre, images.as_ref().map(|i| i as &dyn crate::crate_image::CrateImages));
    drop(images);
    let (_, pm_root) = crates.pop().expect("proc_macro");
    let mut front = crate::cache::ColdFront::default();
    let mut std_deps = Vec::new();
    for (name, root) in &crates {
        let k = prog.load_crate_deferred(name, root, 2021, host(&[]), std_deps.clone()).map_err(|e| (None, e))?;
        front.loaded(&prog, k);
        std_deps.push((prog.syms.intern(name), k));
    }
    let core = std_deps[0].1;
    let t_std = t0.elapsed().as_secs_f64() * 1e3;
    let m_std = crate::memstat::live_of(crate::memstat::Tag::PmHost) >> 20;
    let pm = prog.load_crate_deferred("proc_macro", &pm_root, 2021, host(&[]), std_deps.clone()).map_err(|e| (None, e))?;
    front.loaded(&prog, pm);
    // (boot trace) of them, the crates loaded from their images (no record to write: cache.rs enqueue)
    let imaged_std = (0..prog.crates.len()).filter(|&k| prog.front_ahead.get(k).is_some_and(|a| a.is_empty())).count();
    let mut deps0 = std_deps.clone();
    deps0.push((prog.syms.intern("proc_macro"), pm));
    // dependencies first
    let mut crate_of = vec![u32::MAX; units.len()];
    for i in order {
        let u = &units[i];
        let mut deps = deps0.clone();
        for (d, n) in &u.deps {
            if crate_of[*d] != u32::MAX {
                deps.push((prog.syms.intern(n), crate_of[*d]));
            }
        }
        let cs = graph.cfgs[i].clone();
        struct AllowBoot(bool);
        impl Drop for AllowBoot {
            fn drop(&mut self) {
                if self.0 {
                    set_in_world(true);
                }
            }
        }
        let _allow = if uses_boot[i] {
            set_in_world(false);
            AllowBoot(true)
        } else {
            AllowBoot(false)
        };
        let k = prog.load_crate_deferred(&u.name, &u.src_path, u.edition, cs, deps).map_err(|e| (Some(i), format!("macro crate {}: {}", u.name, e)))?;
        drop(_allow);
        prog.crates[k as usize].proc_macro = u.proc_macro;
        prog.crates[k as usize].harness = u.harness;
        front.loaded(&prog, k);
        crate_of[i] = k;
    }
    let imaged_macros = (deps0.len()..prog.crates.len()).filter(|&k| prog.front_ahead.get(k).is_some_and(|a| a.is_empty())).count();
    let total_macros = prog.crates.len().saturating_sub(deps0.len());
    // their records and graph go with the boot's deferred ones (cache.rs flush_front_graphs)
    front.finish(&mut prog);
    prog.front_sink = None;
    let t_crates = t0.elapsed().as_secs_f64() * 1e3;
    let m_crates = crate::memstat::live_of(crate::memstat::Tag::PmHost) >> 20;
    prog.prelude_crate = Some(core);
    let mode = if replay || (pooled && sess.options.no_codegen) { None } else { crate::cache::mode_from_env(&sess.options) };
    let pending = if mode.is_some() && crate::preload::jobs() > 1 {
        crate::cache::PendingDigests::start(&prog)
    } else { None };
    prog.resolve_imports();
    let t_res = t0.elapsed().as_secs_f64() * 1e3;
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let t_col = t0.elapsed().as_secs_f64() * 1e3;
    let m_col = crate::memstat::live_of(crate::memstat::Tag::PmHost) >> 20;
    // the bridge fn
    let bridge_def = (0..prog.defs.len())
        .map(|i| DefId(i as u32))
        .find(|&d| {
            let def = prog.def(d);
            def.krate == pm && prog.syms.str(def.name) == "bridge" && def.parent != NO_DEF && prog.syms.str(prog.def(def.parent).name) == "__relax"
        })
        .ok_or((None, "std proc_macro has no __relax::bridge".to_string()))?;
    // The host never owns the application's runtime or process-wide tier queues.
    let mut u = crate::jit::Unit::new_aux(prog, tcx, core);
    u.keep_compile_state = true;
    let t_unit = t0.elapsed().as_secs_f64() * 1e3;
    let mut pool = None;
    if let Some(mode) = mode {
        if pooled {
            match WorldPool::open(&u, mode, pending) {
                Ok((cache, writer)) => {
                    pool = writer;
                    u.set_cache(cache);
                }
                Err(e) if crate::preload::trace() => eprintln!("boot-trace: macro world pool unavailable: {e}"),
                Err(_) => {}
            }
        } else if let Ok(cache) = crate::cache::Cache::open_with_pending(&u, mode, pending) {
            u.set_cache(cache);
        }
    }
    let t_cache = t0.elapsed().as_secs_f64() * 1e3;
    let id = u.fn_id(crate::jit::FnKey::Inst(bridge_def, Vec::new()));
    let bridge = u.entry(id);
    // the confined macros: the unit a confinement domain whose host code is std's and the
    // host-run macros' crates, one arena (no fuel: the hang watchdog is the limit; its window
    // bounds the memory), and the bridge's twin as their entry
    let sandbox = if (0..units.len()).any(|i| need[i] && confined[i]) {
        let up: *mut crate::jit::Unit = &mut *u;
        let mut host_too: Vec<u32> = std_deps.iter().map(|&(_, k)| k).chain([pm]).collect();
        host_too.extend((0..units.len()).filter(|&i| need[i] && host_run[i] && crate_of[i] != u32::MAX).map(|i| crate_of[i]));
        unsafe { crate::sandbox::confine_unit(up, MACRO_DOMAIN, &host_too) }
            .and_then(|()| crate::sandbox::new_arena(up, u32::MAX, "the proc-macro world", u64::MAX, 0))
            .map(|a| {
                let t = unsafe { crate::sandbox::twin(up, id) };
                (a, unsafe { (*up).entry(t) })
            })
            .map_err(|e| format!("third-party proc macros run confined under `{} run`, and here they cannot: {}", crate::tool_name(), e))
    } else {
        Err("no confined proc macro in this world".to_string())
    };
    if crate::preload::trace() {
        eprintln!("boot-trace: macro world: std {:.1} ms ({} of {} from images), + macro crates {:.1} ({} of {} from images), + resolve {:.1}, + collect {:.1}, + unit {:.1}, + cache {:.1}, + bridge {:.1} ms", t_std, imaged_std, deps0.len(), t_crates, imaged_macros, total_macros, t_res, t_col, t_unit, t_cache, t0.elapsed().as_secs_f64() * 1e3);
        eprintln!("boot-trace: macro world heap (RELAX_MEM_REPORT): std {} MB, + macro crates {}, + collect {}, + unit {} MB", m_std, m_crates, m_col, crate::memstat::live_of(crate::memstat::Tag::PmHost) >> 20);
    }
    let ns = t0.elapsed().as_nanos() as u64;
    STATS.with(|s| {
        let mut x = s.get();
        x.world_ns += ns;
        s.set(x);
    });
    let confined = (0..units.len()).map(|i| need[i] && confined[i]).collect();
    Ok(World { producers: graph.producers.clone(), u: Box::into_raw(u), pool, bridge, crate_of, entries: Default::default(), broken: Default::default(), confined, sandbox, failed: Vec::new() })
}

/// Address of macro fn `fname` at the root of unit `unit`'s crate in the world.
fn entry_of(w: &World, unit: usize, fname: &str) -> Result<u64, String> {
    if let Some((_, a)) = w.entries.lock().unwrap().iter().find(|(k, _)| k.0 == unit && k.1 == fname) {
        return Ok(*a);
    }
    let k = w.crate_of.get(unit).copied().filter(|&k| k != u32::MAX).ok_or("proc macro producer absent from host")?;
    let a = crate::owner::call(crate::owner::Class::Program, || {
        let u = unsafe { &mut *w.u };
        let prog = &u.prog;
        let root = prog.mods[prog.crates[k as usize].root_mod as usize].def;
        let d = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| {
            let def = prog.def(d);
            def.krate == k && def.parent == root && def.kind == DefKind::Fn && prog.syms.str(def.name) == fname
        });
        d.map(|d| {
            let id = u.fn_id(crate::jit::FnKey::Inst(d, Vec::new()));
            // a confined macro: its twin, as the fn value the bridge's twin calls
            if w.confined[unit] { unsafe { crate::sandbox::fn_value(w.u, id) } } else { Ok(u.entry(id)) }
        })
    });
    let a = a.ok_or_else(|| format!("macro fn `{}` not found", fname))??;
    crate::zone_alloc::compiler_with(|| w.entries.lock().unwrap().push(((unit, fname.to_string()), a)));
    Ok(a)
}

#[repr(C)]
struct BridgeIo {
    f: usize,
    kind: u64,
    inp: *const u8,
    inp_len: usize,
    attr: *const u8,
    attr_len: usize,
    out: *mut u8,
    out_len: usize,
}

/// Watchdog for one expansion (ms): an expansion running longer is a hang, reported at the call.
const CALL_LIMIT_MS: u64 = 10_000;

/// A thread's expansion in progress (wall ns since jit::wall_ns's start; 0: none), watched by
/// one monitor thread for all expanding threads (a watchdog thread per call cost ~100 us, the
/// whole of a small expansion, and its process-wide generation let concurrent calls cancel
/// each other's).
struct WatchSlot {
    tid: u64,
    start: std::sync::atomic::AtomicU64,
    /// its thread has ended: a run's end frees it (`reset_statics`)
    ended: std::sync::atomic::AtomicBool,
}

struct SlotEnds(&'static WatchSlot);

impl Drop for SlotEnds {
    fn drop(&mut self) {
        self.0.start.store(0, std::sync::atomic::Ordering::Release);
        self.0.ended.store(true, std::sync::atomic::Ordering::Release);
    }
}

static WATCH: relax_session::sync::Mutex<Vec<&'static WatchSlot>> = relax_session::sync::Mutex::new(Vec::new());

thread_local! {
    static MY_SLOT: Cell<Option<&'static WatchSlot>> = const { Cell::new(None) };
    static SLOT_ENDS: Cell<Option<SlotEnds>> = const { Cell::new(None) };
}

/// Hosted macro calls running now, on any thread (the settle rebuild's replace checks there are none).
pub fn calls_in_flight() -> usize {
    WATCH.lock().map_or(0, |v| v.iter().filter(|s| s.start.load(std::sync::atomic::Ordering::Acquire) != 0).count())
}

fn watch_begin() -> &'static WatchSlot {
    let slot = MY_SLOT.with(|m| match m.get() {
        Some(s) => s,
        None => {
            let s: &'static WatchSlot = Box::leak(Box::new(WatchSlot { tid: crate::os::thread::current(), start: std::sync::atomic::AtomicU64::new(0), ended: std::sync::atomic::AtomicBool::new(false) }));
            SLOT_ENDS.with(|e| e.set(Some(SlotEnds(s))));
            m.set(Some(s));
            let mut v = WATCH.lock().unwrap();
            if v.is_empty() {
                { let _k = crate::zone_alloc::kept();
                let _ = crate::run_threads::spawn("run-pm-watch", watch_loop);
                }
            }
            v.push(s);
            s
        }
    });
    slot.start.store(crate::jit::wall_ns().max(1), std::sync::atomic::Ordering::Release);
    slot
}

fn watch_loop() {
    let limit = CALL_LIMIT_MS * 1_000_000;
    while crate::run_threads::sleep(std::time::Duration::from_millis(20)) {
        let now = crate::jit::wall_ns();
        for s in WATCH.lock().unwrap().iter() {
            let t = s.start.load(std::sync::atomic::Ordering::Acquire);
            // kicked every 20 ms until it returns: the fault handler ignores a kick that lands
            // outside JIT code (in the compiler) and acts on the next
            if t != 0 && now.saturating_sub(t) > limit {
                crate::os::thread::kick(s.tid);
            }
        }
    }
}

/// One macro call: a derive / function-like macro (`attr` None) or an attribute macro
/// (`attr`: the attribute's arguments; `input`: the item it is on, without it).
fn call(sess: &std::sync::Arc<crate::Session>, entry: &Entry, attr: Option<&TokenStream>, input: &TokenStream, call_span: Span) -> Result<TokenStream, String> {
    let _profile = crate::load_profile::span(sess.runtime.profile, "macro-jit", &entry.fname);
    let t0 = std::time::Instant::now();
    let _mem = crate::memstat::tag(crate::memstat::Tag::PmHost);
    tl_set_once(2, crate::clock::ms_since_start());
    let wait = crate::load_profile::span(sess.runtime.profile, "wait-macro-world", &entry.fname);
    let wa = world_for(sess, entry.unit);
    drop(wait);
    let w = match wa.as_deref() {
        Some(Ok(w)) => w,
        Some(Err(e)) => return Err(format!("proc-macro host: {}", e)),
        None => return Err("a proc macro used while the macro world itself is being built".to_string()),
    };
    if let Some(Some(e)) = w.failed.get(entry.unit) {
        return Err(format!("proc-macro host: {}", e));
    }
    if replaying(sess) && !w.producers.matches(&Producers::capture()) {
        return Err("stale proc macro host during replay".into());
    }
    // Reload's lexer/parser now run off the unit, but the JIT macro world still uses
    // the runtime's process-wide UNIT and TLS machinery. Preserve the original reload
    // serialization for this step. Cached script expansions never enter the host.
    let call_krate = crate::macro_reg::current_call_krate();
    let call_env = crate::macro_reg::current_call_env();
    // Resolve against the caller's registry before dispatching to the owner.
    let pure = crate::macro_reg::pure_producer(entry);
    // While the program's crates load (no program unit yet: no program code runs) and the call is
    // into the final world, the expansion runs on the asking thread: the runtime's unit is that
    // world's for every such call at once, and its lazy compiles are owner requests as any thread's.
    // Expansions of a parse workers' pool then run side by side instead of one at a time on the
    // owner. Later ones (hot reload, a lazy body parsed while the program runs, a stage world's
    // macro while the world is built) keep the owner's serialization.
    let off_owner = crate::run::running_unit().is_null() && wa.as_ref().zip(world_now()).is_some_and(|(a, b)| std::sync::Arc::ptr_eq(a, &b));
    let wait = crate::load_profile::span(sess.runtime.profile, "wait-macro-unit", &entry.fname);
    let body = || -> Result<TokenStream, String> {
    drop(wait);
    let _krate = crate::macro_reg::with_call_node(&call_krate, call_env.as_ref());
    let _held = crate::load_profile::span(sess.runtime.profile, "macro-unit-held", &entry.fname);
    let confined = match w.confined.get(entry.unit) {
        Some(true) => Some(w.sandbox.as_ref().map_err(|e| e.clone())?),
        _ => None,
    };
    if let Some((_, e)) = w.broken.lock().unwrap().iter().find(|(k, _)| k.0 == entry.unit && k.1 == entry.fname) {
        STATS.with(|s| {
            let mut x = s.get();
            x.failed += 1;
            s.set(x);
        });
        return Err(e.clone());
    }
    let f = entry_of(w, entry.unit, &entry.fname)?;
    PH[0].fetch_add(t0.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    let te = std::time::Instant::now();
    let bytes = crate::pm::encode(call_span, input);
    let abytes = attr.map(|a| crate::pm::encode(call_span, a));
    let enc_ns = te.elapsed().as_nanos() as u64;
    let (kind, ap, al) = match &abytes {
        Some(b) => (1u64, b.as_ptr(), b.len()),
        None => (0u64, std::ptr::null(), 0),
    };
    let mut io = BridgeIo { f: f as usize, kind, inp: bytes.as_ptr(), inp_len: bytes.len(), attr: ap, attr_len: al, out: std::ptr::null_mut(), out_len: 0 };
    let tj = std::time::Instant::now();
    if trace() {
        eprintln!("pmhost: enter {:?} unit={} fn={} crate={} input={}{}", std::thread::current().id(), entry.unit, entry.fname, call_krate, bytes.len(), if confined.is_some() { " confined" } else { "" });
    }
    let slot = watch_begin();
    // a confined macro: the bridge's twin in the world's arena, with copies of the input there
    // (the window is all its code reaches); its output range is checked and copied out
    let mut confined_out: Option<Vec<u8>> = None;
    let r = match confined {
        None => {
            // Host code can read files and process state outside our hooks. Unknown kinds
            // disqualify reuse; the marker cannot equal a legacy UTF-8 environment value.
            if !pure {
                crate::crates::note_late_input_in(call_env.as_deref(), &call_krate, 0, UNTRACKED_CALL, Some(UNTRACKED_MARK));
            }
            unsafe { crate::jit::call_jit(w.u, w.bridge, &mut io as *mut BridgeIo as u64) }
        }
        Some((arena, bridge_twin)) => match call_confined(w, arena, *bridge_twin, &io) {
            Ok(Ok(out)) => {
                confined_out = Some(out);
                Ok(0)
            }
            Ok(Err(p)) => Err(p),
            Err(e) => {
                slot.start.store(0, std::sync::atomic::Ordering::Release);
                return Err(e);
            }
        },
    };
    slot.start.store(0, std::sync::atomic::Ordering::Release);
    if trace() {
        eprintln!("pmhost: leave {:?} unit={} fn={} elapsed={:.1}ms", std::thread::current().id(), entry.unit, entry.fname, tj.elapsed().as_secs_f64() * 1e3);
    }
    PH[1].fetch_add(tj.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    match r {
        Ok(_) => {}
        Err(p) => {
            STATS.with(|s| {
                let mut x = s.get();
                x.failed += 1;
                x.call_ns += t0.elapsed().as_nanos() as u64;
                s.set(x);
            });
            let errs = crate::owner::call(crate::owner::Class::Program, || {
                let u = unsafe { &mut *w.u };
                let errs = std::mem::take(&mut u.errors);
                if trace() {
                    eprintln!("pmhost: report {}", u.report(&p));
                    for e in &errs {
                        eprintln!("pmhost:   {}", e);
                    }
                }
                errs
            });
            let first = errs.first().cloned().unwrap_or_default();
            let msg = format!("`{}` {}: {}", entry.fname, p.kind, if first.is_empty() { p.message.clone() } else { first });
            if p.message.starts_with("compile error in") {
                crate::zone_alloc::compiler_with(|| w.broken.lock().unwrap().push(((entry.unit, entry.fname.clone()), msg.clone())));
            }
            return Err(msg);
        }
    }
    let out: &[u8] = match &confined_out {
        Some(o) => o,
        None if io.out.is_null() => return Err("proc macro returned no output".to_string()),
        None => unsafe { std::slice::from_raw_parts(io.out, io.out_len) },
    };
    tl_set_once(3, crate::clock::ms_since_start());
    let td = std::time::Instant::now();
    let ts = crate::pm::decode_stream(out).ok_or("proc macro output is malformed")?;
    let dec_ns = td.elapsed().as_nanos() as u64;
    let tz = std::time::Instant::now();
    // Macro calls can run while lazy/spec compilers update this unit's counters.
    let (cns, cnt) = crate::owner::call(crate::owner::Class::Program, || {
        let st = unsafe { &(*w.u).stats };
        (st.typeck_ns + st.lower_ns + st.opt_ns + st.codegen_ns, st.compiled as u64)
    });
    STATS.with(|s| {
        let mut x = s.get();
        x.calls += 1;
        x.call_ns += t0.elapsed().as_nanos() as u64;
        x.encode_ns += enc_ns;
        x.out_bytes += out.len() as u64;
        x.decode_ns += dec_ns;
        x.compile_ns = cns;
        x.compiled = cnt;
        s.set(x);
    });
    PH[2].fetch_add(tz.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    Ok(ts)
    };
    if off_owner { body() } else { crate::owner::call(crate::owner::Class::Program, body) }
}


/// A confined macro's call: the bridge's twin runs in the world's arena on a copy of `io` and its
/// input there. Ok(Ok(the output bytes)), Ok(Err(the panic or fault that ended it: the arena
/// state before it is back)), or Err (the call could not start).
fn call_confined(w: &World, arena: &crate::sandbox::Arena, bridge_twin: u64, io: &BridgeIo) -> Result<Result<Vec<u8>, crate::jit::PanicInfo>, String> {
    use crate::sandbox as sb;
    let depth = sb::entry_depth();
    let saved = sb::save();
    sb::enter_arena(arena).map_err(|_| "the proc-macro world's arena cannot be entered on this thread".to_string())?;
    let put = |p: *const u8, len: usize| -> u64 {
        let a = sb::arena_alloc(len.max(1) as u64, 16);
        if a != 0 && len != 0 {
            unsafe { std::ptr::copy_nonoverlapping(p, a as *mut u8, len) };
        }
        a
    };
    let inp = put(io.inp, io.inp_len);
    let attr = if io.attr.is_null() { 0 } else { put(io.attr, io.attr_len) };
    let at = sb::arena_alloc(std::mem::size_of::<BridgeIo>() as u64, 8);
    if inp == 0 || at == 0 || (!io.attr.is_null() && attr == 0) {
        for p in [inp, attr, at] {
            sb::arena_free(p);
        }
        sb::leave();
        return Err("the macro's input does not fit the proc-macro world's arena".to_string());
    }
    unsafe {
        (at as *mut BridgeIo).write(BridgeIo { f: io.f, kind: io.kind, inp: inp as *const u8, inp_len: io.inp_len, attr: attr as *const u8, attr_len: io.attr_len, out: std::ptr::null_mut(), out_len: 0 })
    };
    let r = unsafe { crate::jit::call_jit(w.u, bridge_twin, at) };
    if let Err(p) = r {
        // (the arena state of the call is gone: its input copies stay in the heap)
        sb::entry_recover(depth);
        sb::restore(saved);
        return Ok(Err(p));
    }
    let (out, out_len) = unsafe { ((*(at as *const BridgeIo)).out as u64, (*(at as *const BridgeIo)).out_len as u64) };
    let bytes = unsafe { sb::arena_bytes(out, out_len) }.map(|b| b.to_vec());
    for p in [out, inp, attr, at] {
        sb::arena_free(p);
    }
    sb::leave();
    bytes.map(Ok).ok_or_else(|| "the proc macro's output lies outside its arena".to_string())
}

/// After the program's files are loaded (no more expansions), and in the quit write and the exit's
/// write (a world alive then is never dropped, so its drop's write never runs): the world's newly
/// compiled code goes to the disk cache.
pub fn flush_cache() {
    let stages = BOOT_WORLDS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for w in stages.into_iter().map(Some).chain([world_now()]) {
        if let Some(Ok(w)) = w.as_deref() {
            let batch = crate::owner::call(crate::owner::Class::Program, || {
                let u = unsafe { &mut *w.u };
                u.flush_cache_records();
                let c = u.cache.as_mut()?;
                if w.pool.is_some() { return Some(c.take_live()); }
                let _ = c.flush();
                None
            });
            if let (Some(pool), Some(batch)) = (&w.pool, batch) { pool.publish(batch); }
        }
    }
}

/// The world's disk-cache counters (boot trace).
pub fn cache_line() -> String {
    match world_now().as_deref() {
        Some(Ok(w)) => {
            let u = unsafe { &*w.u };
            match u.cache.as_ref() {
                Some(c) => format!("world cache: {} hits, {} misses, {} recorded", c.stats.hits, c.stats.misses, c.stats.recorded),
                None => "world cache: off".to_string(),
            }
        }
        _ => "no world".to_string(),
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&TL, [const { std::sync::atomic::AtomicU64::new(0) }; 6]);
    reset(&PH, [const { std::sync::atomic::AtomicU64::new(0) }; 3]);
    reset(&REPLAYS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&WORLD, relax_session::sync::Mutex::new(None));
    reset(&BOOT_WORLDS, relax_session::sync::Mutex::new(Vec::new()));
    WATCH.lock().unwrap_or_else(|e| e.into_inner()).retain(|s| {
        let ended = s.ended.load(std::sync::atomic::Ordering::Acquire);
        if ended {
            drop(Box::from_raw(*s as *const WatchSlot as *mut WatchSlot));
        }
        !ended
    });
}

/// Tests: a world is alive (a stand-in that is no world: a call through it fails).
#[cfg(test)]
pub(crate) fn stand_in_world() {
    *WORLD.lock().unwrap() = Some(std::sync::Arc::new(Err("stand-in".into())));
}

#[cfg(test)]
mod tests {
    use super::{replaying, ReplayScope};

    #[test]
    fn a_replays_load_is_known_on_its_workers_alone() {
        isolated_test!(a_replays_load_is_known_on_its_workers_alone, cores = 2);
        let session = std::sync::Arc::new(crate::Session::default());
        let elsewhere = |sess: &std::sync::Arc<crate::Session>| std::thread::scope(|s| s.spawn(|| replaying(sess)).join().unwrap());
        let replay = ReplayScope::enter();
        assert_eq!(crate::preload::jobs(), 1);
        let load = replay.load(&session);
        let own = load.session().clone();
        assert!(crate::preload::jobs() > 1);
        assert!(replaying(&session) && elsewhere(&own) && !elsewhere(&session));
        drop(load);
        assert_eq!(crate::preload::jobs(), 1);
        assert!(!elsewhere(&own));
        drop(replay);
        assert!(!replaying(&session));
    }

    #[test]
    fn host_nodes_keep_their_own_late_inputs_and_refuse_a_shared_preload_key() {
        isolated_test!(host_nodes_keep_their_own_late_inputs_and_refuse_a_shared_preload_key);
        use std::sync::Arc;
        let session = Arc::new(crate::Session::default());
        let unit = |v: &str| crate::macro_reg::UnitInfo {
            name: "host_twin".into(), src_path: "host_twin/lib.rs".into(), edition: 2021, features: Vec::new(), deps: Vec::new(),
            proc_macro: false, harness: false, registry: false, cfgs: vec!["mode=\"host\"".into()], env: vec![("HOST_VALUE".into(), v.into())],
        };
        let units = [unit(""), unit("second")];
        let graph = super::HostGraph::new(&session, &units, super::Producers::capture()).unwrap();
        assert_ne!(graph.envs[0].node(), graph.envs[1].node());
        assert!(graph.register(&mut super::Program::new(&session), &[true, true], &[]).is_err());
        let _single = super::SingleLoad::when(true);
        for (i, u) in units.iter().enumerate() {
            let mut prog = super::Program::new(&session);
            let source = br#"#[cfg(mode = "host")] const VALUE: &str = env!("HOST_VALUE");"#;
            prog.sources = Arc::new(prog.sources.overlay(&u.src_path, Arc::from(&source[..])));
            graph.register(&mut prog, &[i == 0, i == 1], &[]).unwrap();
            let k = prog.load_crate_deferred(&u.name, &u.src_path, u.edition, graph.cfgs[i].clone(), Vec::new()).unwrap();
            assert_eq!(prog.crates[k as usize].node(), Some(graph.envs[i].node()));
        }
        for (env, value) in graph.envs.iter().zip(["", "second"]) {
            assert_eq!(crate::sip::late_inputs_of_node(env.node()),
                [(crate::sip::LATE_ENV, "HOST_VALUE".to_string(), crate::sip::late_hash(Some(value.as_bytes())))]);
        }
    }

    #[test]
    fn codedb_replay_restricts_the_host_to_one_producer_closure() {
        isolated_test!(codedb_replay_restricts_the_host_to_one_producer_closure);
        let unit = |name: &str, proc_macro: bool, deps| crate::macro_reg::UnitInfo {
            name: name.into(), src_path: format!("{name}/lib.rs"), edition: 2021, features: Vec::new(), deps,
            proc_macro, harness: false, registry: false, cfgs: Vec::new(), env: Vec::new(),
        };
        let units = [
            unit("shared", false, vec![]),
            unit("nested", true, vec![(0, "shared".into())]),
            unit("requested", true, vec![(1, "nested".into())]),
            unit("unrelated", true, vec![(0, "shared".into())]),
            unit("app", false, vec![(2, "requested".into()), (3, "unrelated".into())]),
        ];
        let graph = super::HostGraph::new(&Default::default(), &units, super::Producers::capture()).unwrap();
        assert_eq!(graph.needed(Some(2)).unwrap(), [true, true, true, false, false]);
        assert_eq!(graph.needed(Some(3)).unwrap(), [true, false, false, true, false]);
        assert_eq!(graph.needed(None).unwrap(), [true, true, true, true, false]);
        assert!(graph.needed(Some(4)).is_err());
    }

    #[test]
    fn eager_host_preload_uses_the_loaders_aliases_and_crate_order() {
        isolated_test!(eager_host_preload_uses_the_loaders_aliases_and_crate_order);
        let unit = |name: &str, proc_macro, deps| crate::macro_reg::UnitInfo {
            name: name.into(), src_path: format!("{name}/lib.rs"), edition: 2021, features: Vec::new(), deps,
            proc_macro, harness: false, registry: false, cfgs: Vec::new(), env: Vec::new(),
        };
        let units = [
            unit("producer", true, vec![(2, "renamed".into()), (3, "proc_macro".into())]),
            unit("app", false, vec![(0, "producer".into())]),
            unit("helper", false, vec![]),
            unit("proc_macro", false, vec![]),
        ];
        let sess = Default::default();
        let graph = super::HostGraph::new(&sess, &units, super::Producers::capture()).unwrap();
        let mut pre = super::world_std_crates("sysroot", &crate::cfg::CfgSet::machine(&sess, &[]));
        let std = pre.len();
        let need = [true, false, true, false];
        assert_eq!(graph.load_order(&need, Some(&mut pre)), [2, 0]);
        assert_eq!(graph.load_order(&need, None), [2, 0]);
        assert_eq!(pre.len(), std + 2);
        assert_eq!(pre[std].name, "helper");
        let producer = &pre[std + 1];
        assert_eq!(producer.name, "producer");
        assert_eq!(producer.deps, [("renamed".into(), "helper".into())]);
        assert_eq!(producer.image_deps, (0..=std).collect::<Vec<_>>());
        assert_eq!(producer.image_dep_names.last(), producer.deps.first());
        assert_eq!(producer.cfg.set, graph.cfgs[0].set);
    }

    #[test]
    fn only_parser_owned_attributes_skip_world_prewarm() {
        use crate::macro_reg::{Entry, Kind, Reg, UnitInfo};
        let unit = |name: &str| UnitInfo {
            name: name.into(), src_path: format!("{name}/lib.rs"), edition: 2021, features: Vec::new(), deps: Vec::new(),
            proc_macro: true, harness: false, registry: false, cfgs: Vec::new(), env: Vec::new(),
        };
        let reg = Reg { units: vec![unit("relax_attr"), unit("other")], ..Default::default() };
        let skip = |unit, kind, name: &str| super::parser_attribute(&reg, &Entry { unit, kind, fname: name.into() });
        for name in ["relax", "no_panic", "requires"] {
            assert!(skip(0, Kind::Attr, name));
            assert!(!skip(1, Kind::Attr, name));
            assert!(!skip(0, Kind::Derive, name));
            assert!(!skip(0, Kind::Bang, name));
        }
        assert!(!skip(0, Kind::Attr, "custom"));
    }

    /// Off the owner (no running program) a world build keeps its parse workers; the single-thread
    /// load it sets on the owner is the thread's own and goes back to what it was, an outer one
    /// included.
    #[test]
    fn a_single_world_load_is_the_owners_and_restores_the_thread() {
        assert!(!super::single_world_load(), "a test thread is not the owner");
        let single = || crate::preload::SINGLE.with(|s| s.get());
        {
            let _off = super::SingleLoad::when(false);
            assert!(!single(), "off: untouched");
            let _on = super::SingleLoad::when(true);
            assert!(single(), "on");
        }
        assert!(!single(), "restored");
        crate::preload::SINGLE.with(|s| s.set(true));
        drop(super::SingleLoad::when(true));
        assert!(single(), "an outer single load stays");
        crate::preload::SINGLE.with(|s| s.set(false));
    }

    /// The worlds stay while a world is being built (BUILDING held by its builder): the build's
    /// crates expand a stage's macros there. A free after the build takes them.
    #[test]
    fn a_world_build_in_flight_keeps_the_worlds() {
        isolated_test!(a_world_build_in_flight_keeps_the_worlds);
        let stand_in = || std::sync::Arc::new(Err::<super::World, String>("stand-in".into()));
        super::BOOT_WORLDS.lock().unwrap().push(stand_in());
        *super::WORLD.lock().unwrap() = Some(stand_in());
        {
            let _building = super::BUILDING.lock().unwrap();
            assert!(!std::thread::spawn(super::free_world).join().unwrap(), "nothing goes while a build is in flight");
            assert!(super::world_alive(), "the world and the stage world stay");
        }
        assert!(super::free_world(), "the world goes after the build");
        assert!(!super::world_alive(), "and the stage world with it");
    }

    /// A live test session keeps a macro world when its own crates can reach a hosted macro, read
    /// from the registered graph, with no macro called (relax issue 223: a load that restored those
    /// crates from the cache called none, so the world went and the first edit built it again).
    #[test]
    fn own_crates_that_reach_a_hosted_macro_keep_the_world() {
        isolated_test!(own_crates_that_reach_a_hosted_macro_keep_the_world);
        super::install();
        let unit = |name: &str, deps: Vec<(usize, String)>, proc_macro: bool| crate::macro_reg::UnitInfo {
            name: name.into(), src_path: format!("/nowhere/{name}/lib.rs"), edition: 2021, features: Vec::new(), deps, proc_macro,
            harness: false, registry: false, cfgs: Vec::new(), env: Vec::new(),
        };
        let reg = crate::macro_reg::Reg {
            units: vec![unit("app", vec![(1, "mac".into())], false), unit("mac", Vec::new(), true), unit("other", Vec::new(), false)],
            derives: vec![("Hosted".into(), crate::macro_reg::Entry { unit: 1, fname: "derive_hosted".into(), kind: crate::macro_reg::Kind::Derive })],
            ..Default::default()
        };
        crate::macro_reg::REG.with(|r| *r.borrow_mut() = Some(reg));
        assert!(crate::macro_reg::hosted_reachable(&["app"]), "a crate whose dependency is a hosted proc macro keeps the world");
        assert!(!crate::macro_reg::hosted_reachable(&["other"]), "a crate that reaches no proc macro does not");
        assert!(crate::macro_reg::hosted_reachable(&["other", "app"]), "one own crate that reaches one is enough");
        assert!(!super::world_alive(), "the answer builds no world");
    }

    fn test_world(u: Box<crate::jit::Unit>, pool: Option<super::WorldPool>) -> super::World {
        super::World {
            producers: super::Producers::capture(),
            u: Box::into_raw(u), pool, bridge: 0, crate_of: vec![0], entries: Default::default(), broken: Default::default(),
            confined: vec![false], sandbox: Err("no arena in this test".into()), failed: Vec::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn pooled_world_relinks_only_the_same_producer_and_dependency_sources() {
        isolated_test!(pooled_world_relinks_only_the_same_producer_and_dependency_sources, cores = 2);
        use crate::cache::{Mode, PoolBackendMode, tests::{slot, unit_over}};
        let checkout = crate::run::desktop_pool_tests::Checkout::new();
        crate::dirs::set_workspace_dir(checkout.path().into());
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let producer = "#![no_std] pub fn leaf() -> u64 { 7 } pub fn other() -> u64 { helper::value() }";
        let helper = "#![no_std] pub fn value() -> u64 { 1 }";
        let open = |p: &str, h: &str, mode| {
            std::fs::write(checkout.0.join("producer.rs"), p).unwrap();
            std::fs::write(checkout.0.join("helper.rs"), h).unwrap();
            super::set_in_world(true);
            let (mut u, crates) = unit_over(&checkout.0, &[("helper", &[]), ("producer", &["helper"])]);
            u.aux = true;
            let (cache, pool) = super::WorldPool::open(&u, mode, None).unwrap();
            super::set_in_world(false);
            assert!(cache.pool_only());
            assert_eq!(pool.is_some(), mode == Mode::On);
            let leaf = slot(&u, crates["producer"], "leaf");
            let other = slot(&u, crates["producer"], "other");
            (u, cache, pool, leaf, other)
        };
        crate::sip::note_late_input("helper", crate::sip::LATE_ENV, "HOST_VALUE", Some(b"first"));
        let (mut u, mut cache, pool, leaf, _) = open(producer, helper, Mode::On);
        assert!(cache.lookup(&mut u, leaf).is_none());
        // Relocation-free test bytes are linked but never executed.
        cache.record(&u, leaf, &[0; 4], &[], &[], 1);
        u.set_cache(cache);
        *super::WORLD.lock().unwrap() = Some(std::sync::Arc::new(Ok(test_world(u, pool))));
        let mut program = super::Program::new(&Default::default());
        let held = super::world_now().unwrap();
        crate::front::spill_precompile_files(&mut program, &checkout.0).unwrap();
        assert!(super::world_alive(), "an expansion still owns the world");
        drop(held);
        crate::front::spill_precompile_files(&mut program, &checkout.0).unwrap();
        assert!(!super::world_alive(), "the spill joined retirement and publication");

        for (p, h, hit) in [(format!("{producer} ").as_str(), helper, false),
            (producer, helper.replace('1', "2").as_str(), false), (producer, helper, true)] {
            let (mut u, mut cache, _, leaf, _) = open(p, h, Mode::ReadOnly);
            let linked = cache.lookup(&mut u, leaf).map(|code| code.0);
            assert_eq!(linked.as_deref(), hit.then_some(&[0; 4][..]));
            u.retired = true;
        }

        let (mut u, mut cache, pool, leaf, other) = open(producer, helper, Mode::On);
        assert_eq!(cache.lookup(&mut u, leaf).unwrap().0, [0; 4]);
        cache.record(&u, other, &[1; 4], &[], &[], 1);
        assert_eq!(cache.stats.recorded, 1);
        pool.as_ref().unwrap().publisher.note_source_mutation();
        u.set_cache(cache);
        *super::WORLD.lock().unwrap() = Some(std::sync::Arc::new(Ok(test_world(u, pool))));
        super::flush_cache();
        assert!(super::free_world());
        let (mut u, mut cache, _, leaf, other) = open(producer, helper, Mode::ReadOnly);
        assert_eq!(cache.lookup(&mut u, leaf).unwrap().0, [0; 4]);
        assert!(cache.lookup(&mut u, other).is_none(), "a source move must abort the new generation");
        u.retired = true;
        drop((u, cache));
        crate::sip::note_late_input("helper", crate::sip::LATE_ENV, "HOST_VALUE", Some(b"second"));
        let (mut u, mut cache, _, leaf, _) = open(producer, helper, Mode::Verify);
        assert!(cache.lookup(&mut u, leaf).is_none(), "the dependency's observed environment changed");
        u.retired = true;
    }

    /// A world that goes (free_world after a module load or a run's end) writes the records its
    /// unit still held: code a world built after the boot's flush compiled was lost, and compiled
    /// again by the next run (relax PR 222). A second open of its cache reads the record back.
    #[test]
    fn a_retired_world_writes_its_last_cache_records() {
        isolated_test!(a_retired_world_writes_its_last_cache_records);
        let dir = std::env::temp_dir().join(format!("relax-world-retire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let unit = || {
            let source = dir.join("lib.rs");
            std::fs::write(&source, "pub fn value() -> u32 { 42 }").unwrap();
            let session = std::sync::Arc::new(crate::Session::default());
            let mut prog = crate::program::Program::new(&session);
            prog.load_crate("macro_body", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), Vec::new()).unwrap();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            crate::jit::Unit::new(prog, tcx, 0)
        };
        let mut first = unit();
        first.aux = true;
        let mut cache = crate::cache::Cache::open_in(&first, crate::cache::Mode::On, dir.join("cache")).unwrap();
        cache.record_test_warnings(&[7], &["a late macro record".into()]);
        first.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        drop(std::sync::Arc::new(Ok::<_, String>(test_world(first, None))));
        let second = unit();
        let cache = crate::cache::Cache::open_in(&second, crate::cache::Mode::On, dir.join("cache")).unwrap();
        let back = cache.test_warnings(&[7]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(back, Some(vec!["a late macro record".into()]), "the retired world's record is not on disk");
    }
}
