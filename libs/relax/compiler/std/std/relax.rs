//! Relax-only: run-time modules. A program running under Relax
//! (`cfg(relax)`) loads a Rust source file as a module, takes typed fn pointers to its
//! exports, edits it live and unloads it. A failed load or edit changes nothing and returns
//! the compiler's one-line errors.
//!
//! ```ignore
//! let m = std::relax::Module::load("fx_rings", "effects/rings.rs", &["vj_fx"])?;
//! let frame: fn(&mut FxState, f32) = m.get("frame")?;
//! ```

pub use crate::sync::held_lock::held_lock;

use crate::string::String;

/// The harness `makepad test <package>` runs a crate's `#[test]` fns with (libtest's semantics).
#[doc(hidden)]
pub mod test;

// These entries only exchange scalars; every input is valid. No pointers or
// caller-owned buffers cross the loader boundary.
extern "C" {
    #[link_name = "__relax_live_edit_enabled"]
    pub safe fn live_edit_enabled() -> bool;
    /// Registers the wake for the program's event loop, called after each installed
    /// live patch (from the watcher thread).
    #[link_name = "__relax_on_patch"]
    pub safe fn on_patch(wake: extern "C" fn());
    /// The runner hosts the process's main thread (`makepad run` of a HAL program: the provided
    /// HAL's main loop runs there and `main` runs on a thread of its own). False under the bare
    /// `relax` runner, where the program's own HAL runs its main loop as in its rustc build.
    #[link_name = "__relax_main_hosted"]
    pub safe fn main_hosted() -> bool;
}

extern "C" {
    fn __relax_realtime(root: usize, data: usize, meta: usize, wake: usize) -> u64;
    fn __relax_realtime_ready(ticket: u64) -> bool;
    fn __relax_realtime_compiled(ticket: u64) -> bool;
    fn __relax_realtime_lazy(ticket: u64) -> u32;
    fn __relax_realtime_misses() -> u64;
    fn __relax_realtime_holes() -> u64;
    fn __relax_realtime_thread();
    fn __relax_realtime_arm(on: bool);
}

/// The type whose code `realtime` names (its address is the root's identity, not a call).
fn __realtime_root<T: ?Sized>(_: &T) {}

/// What `realtime` marked is compiled once `ready` says so.
#[derive(Clone, Copy, Debug)]
pub struct Realtime(u64);

impl Realtime {
    /// Hand the code to the real-time thread now: everything the mark reaches is compiled, or the
    /// wait for it reached its bound (a few hundred ms: audio starts promptly, what is still
    /// missing compiles on its first call there).
    pub fn ready(&self) -> bool {
        self.0 == 0 || unsafe { __relax_realtime_ready(self.0) }
    }

    /// The strict `ready`: everything the mark reaches is compiled and nothing real-time code can
    /// reach still compiles on its first call. Never true because a wait ran out: what gates arming
    /// a machine. It turns false again while new code (a live patch, a new trait object of a type
    /// the code calls through) has callees the compiler has not reached yet.
    pub fn compiled(&self) -> bool {
        self.0 == 0 || unsafe { __relax_realtime_compiled(self.0) }
    }

    /// How many fns real-time code can reach that would compile on their first call (0: none;
    /// at least 1 until this mark's reach is done). The reach is shared by every mark, so this
    /// counts what any real-time root still waits for.
    pub fn lazy(&self) -> u32 {
        if self.0 == 0 { 0 } else { unsafe { __relax_realtime_lazy(self.0) } }
    }

    /// Freezes live edits of real-time code while the guard lives: a patch that would replace
    /// code real-time code can reach is held (the edit is answered "frozen") and applies once the
    /// last guard is dropped. Edits of other code patch as usual.
    pub fn arm(&self) -> RealtimeArmed {
        unsafe { __relax_realtime_arm(true) };
        RealtimeArmed(())
    }
}

/// `Realtime::arm`'s guard: live edits of real-time code wait until it (and every other) is dropped.
#[derive(Debug)]
pub struct RealtimeArmed(());

impl Drop for RealtimeArmed {
    fn drop(&mut self) {
        unsafe { __relax_realtime_arm(false) };
    }
}

/// How many lazy compiles real-time threads met so far (each stalled its thread for the
/// compile): 0 is the goal; a rise names a hole in what `realtime` reached.
pub fn realtime_misses() -> u64 {
    unsafe { __relax_realtime_misses() }
}

/// Holes found so far in what `realtime` reached: real-time code replaced by code whose callees
/// were not compiled ahead, or code of the set that references fns outside it. Each is reported
/// when found and walked then; 0 is the invariant (a hole is how a lazy compile can reach a
/// real-time thread before `realtime_misses` counts one).
pub fn realtime_holes() -> u64 {
    unsafe { __relax_realtime_holes() }
}

/// The calling thread is a real-time thread from now on: its lazy compiles count in
/// `realtime_misses` (and are reported), as a thread with a real-time policy or one named in
/// RELAX_RT_THREADS. For a thread that runs real-time code without that policy (a box that
/// refuses SCHED_FIFO, a test standing in for the device's thread).
pub fn realtime_thread() {
    unsafe { __relax_realtime_thread() }
}

/// The code reachable from `x` runs on a real-time thread (an audio device's callback, a
/// thread with a real-time policy): it must never wait for a compile. Under Relax everything
/// it can reach -- the closure or fn's body, what that calls, the methods of the trait objects
/// it calls through, now and as new ones are made -- is compiled ahead of the first call, in the
/// background: the caller does not wait. Hand the code to the real-time thread once the ticket
/// is `ready`; `wake` (if any) is called on a thread of its own then. Pass the closure or fn
/// itself, or `&*boxed` for a trait object; `x` is only read during this call.
pub fn realtime<T: ?Sized>(x: &T, wake: Option<extern "C" fn()>) -> Realtime {
    let p: *const T = x;
    // a trait object's (or slice's) metadata is the word after the data pointer
    let meta = if crate::mem::size_of::<*const T>() == 2 * crate::mem::size_of::<usize>() {
        unsafe { *(&p as *const *const T as *const usize).add(1) }
    } else {
        0
    };
    let root = __realtime_root::<T> as fn(&T) as usize;
    let wake = wake.map_or(0, |w| w as usize);
    Realtime(unsafe { __relax_realtime(root, p as *const u8 as usize, meta, wake) })
}

extern "C" {
    fn __relax_budget_enter(module: u64, token: u64) -> u32;
    fn __relax_budget_leave();
    fn __relax_budget_new(fuel: u64, growth: u64) -> u64;
    fn __relax_budget_drop(token: u64);
    fn __relax_budget_read(token: u64, out: *mut [u64; 4]);
    fn __relax_budget_reset(token: u64, fuel: u64, growth: u64);
    fn __relax_host_new(module: u64, ptr: u64, ty: *const u8, len: usize) -> u64;
    fn __relax_host_drop(id: u64);
    fn __relax_host_acquire(id: u64, ty: *const u8, len: usize) -> u64;
    fn __relax_host_release(id: u64);
    fn __relax_sb_string_copy(p: u64, len: u64, out: *mut u8) -> u32;
    fn __relax_module_load(name: *const u8, nlen: usize, path: *const u8, plen: usize, deps: *const u8, dlen: usize) -> u64;
    fn __relax_module_load_src(name: *const u8, nlen: usize, path: *const u8, plen: usize, src: *const u8, slen: usize, deps: *const u8, dlen: usize) -> u64;
    fn __relax_module_load_stream(name: *const u8, nlen: usize, path: *const u8, plen: usize, src: *const u8, slen: usize, deps: *const u8, dlen: usize) -> u64;
    fn __relax_module_stream(h: u64, src: *const u8, slen: usize, kept: *mut usize) -> u32;
    fn __relax_module_stream_settled(h: u64) -> u32;
    fn __relax_module_stream_hold(h: u64, on: u32) -> u32;
    fn __relax_module_get(h: u64, name: *const u8, nlen: usize, ty: *const u8, tlen: usize) -> u64;
    fn __relax_module_replace(h: u64, src: *const u8, slen: usize) -> u32;
    fn __relax_module_unload(h: u64);
    fn __relax_module_error(buf: *mut u8, cap: usize) -> usize;
    fn __relax_guard_enter(deadline_ms: u64) -> u64;
    fn __relax_guard_leave(token: u64);
    fn __relax_sb_enter(module: u32) -> u32;
    fn __relax_sb_leave();
    fn __relax_sb_alloca(size: usize, align: usize) -> usize;
    fn __relax_sb_stats(out: *mut [u64; 5]);
    fn __relax_domain_id() -> u32;
    fn __relax_restart_supported();
    fn __relax_restart_requested() -> u32;
    fn __relax_restart_reason(buf: *mut u8, cap: usize) -> usize;
    fn __relax_patched_files(since: u64, buf: *mut u8, cap: usize) -> usize;
    fn __relax_restored_state(buf: *mut u8, cap: usize) -> usize;
    fn __relax_restart_saved_ms() -> f64;
    fn __relax_restart_now(state: *const u8, len: usize);
    fn __relax_hot_load_failed(why: *const u8, len: usize);
    fn __relax_live_stream(path: *const u8, plen: usize, text: *const u8, len: usize) -> u32;
    fn __relax_live_log(line: *const u8, len: usize);
    fn relax_store_file(u: *const u8, un: usize, c: *const u8, cn: usize, p: *const u8, pn: usize, out: *mut *const u8, out_len: *mut usize) -> u64;
    fn relax_vfs_release(id: u64);
}

/// One file of a git repository in Relax's stores (`url` as a run spec names it, the 40-hex
/// `commit`, `path` inside the repository): None when the store does not keep that commit
/// (e.g. a release downloaded but not run yet) or has no such file.
pub fn store_file(url: &str, commit: &str, path: &str) -> Option<crate::vec::Vec<u8>> {
    let (mut p, mut n) = (core::ptr::null(), 0usize);
    let id = unsafe { relax_store_file(url.as_ptr(), url.len(), commit.as_ptr(), commit.len(), path.as_ptr(), path.len(), &mut p, &mut n) };
    if id == 0 {
        return None;
    }
    let v = unsafe { core::slice::from_raw_parts(p, n) }.to_vec();
    unsafe { relax_vfs_release(id) };
    Some(v)
}

/// Streams source into a loaded file. Returns 0 for applied/partial, 1 for incomplete
/// with nothing applied, 2 for needs restart, or 3 for refused. Relax's live watcher drains
/// coalesced prefixes and reports errors after a one-second stall.
pub fn live_stream(path: &str, text: &str) -> u32 {
    unsafe { __relax_live_stream(path.as_ptr(), path.len(), text.as_ptr(), text.len()) }
}

/// Struct layouts edited live in transactions newer than `since_generation`: one line
/// "<generation>\t<type path>" per struct (the type path as `core::any::type_name` spells it
/// under Relax). Empty when nothing changed. A layout edit also bumps `style_generation`.


/// Adds one JSON line to the live session's log (the scoreboard: the restart's kept/lost report).
pub fn live_log(json_line: &str) {
    unsafe { __relax_live_log(json_line.as_ptr(), json_line.len()) }
}

// ---- engine requests (the inspect channel's `engine_request` events)

extern "C" {
    fn __relax_engine_request(p: *const u8, n: usize, buf: *mut u8, cap: usize) -> usize;
    fn __relax_engine_replies(after: u64, buf: *mut u8, cap: usize) -> usize;
}

/// A change the program needs in its engine's code, for whoever maintains that code (an
/// in-game AI asks for a verb the engine lacks). Every field is plain text, bounded by the host.
pub struct EngineRequest<'a> {
    /// the game (or document) it is about
    pub game: &'a str,
    /// one line: what is needed
    pub summary: &'a str,
    /// what exactly, and why
    pub details: &'a str,
    /// the conversation that led to it (an excerpt)
    pub context: &'a str,
    /// where answers go inside the program (e.g. a chat session id); carried back verbatim
    pub reply_route: &'a str,
}

/// Posts `req` on the observation channel (an `engine_request` event, with this app, node and
/// pid). Returns the request's id, which every answer names.
pub fn post_engine_request(req: &EngineRequest) -> Result<String, String> {
    let mut record = String::new();
    for (i, f) in [req.game, req.summary, req.details, req.context, req.reply_route].iter().enumerate() {
        if i > 0 {
            record.push('\0');
        }
        record.push_str(&f.replace('\0', ""));
    }
    let mut buf = [0u8; 512];
    let n = unsafe { __relax_engine_request(record.as_ptr(), record.len(), buf.as_mut_ptr(), buf.len()) };
    let text = String::from_utf8_lossy(&buf[..n.min(buf.len())]).into_owned();
    match text.strip_prefix('!') {
        Some(why) => Err(why.to_string()),
        None => Ok(text),
    }
}

/// This program's engine-request stream after record `after` (0: all kept), one JSON object
/// per line: `{"seq":..,"id":..,"status":..,"summary":..,"message":..,"at_ms":..}`. Status
/// `posted` (the request itself), `received|working|deployed|declined|note` (answers), or
/// `code_update` (id "": a live edit was applied to this process; message says how and what).
/// Pass the last `seq` seen to get only newer ones; 0 rebuilds the whole history.
pub fn engine_replies(after: u64) -> String {
    unsafe {
        let mut cap = 4096usize;
        loop {
            let mut v: crate::vec::Vec<u8> = crate::vec::Vec::with_capacity(cap);
            let n = __relax_engine_replies(after, v.as_mut_ptr(), cap);
            if n <= cap {
                v.set_len(n);
                return String::from_utf8_lossy(&v).into_owned();
            }
            cap = n + 1024;
        }
    }
}

/// After a restart: when the edit that caused it was saved (unix ms), for save -> back on screen.
pub fn restart_saved_ms() -> Option<f64> {
    Some(unsafe { __relax_restart_saved_ms() }).filter(|v| *v > 0.0)
}

// ---- state-preserving restart (live sessions: an edit Relax cannot patch in place)

/// The id of the app domain the calling thread runs in: 0 is the process's own app, a hosted
/// app (started by a window manager) has its own id. Process-wide resources (signal handlers) are
/// the process's app's; a hosted app's background workers must end with it (domain teardown
/// waits for its threads and never terminates one).
pub fn domain() -> u32 {
    unsafe { __relax_domain_id() }
}

/// The program (its app framework) can restart with its state: from now on an edit that needs a
/// restart asks for one through `restart_requested` instead of only being reported.
pub fn restart_supported() {
    unsafe { __relax_restart_supported() }
}

/// A restart is due: at the next safe point, snapshot what the user sees and call `restart_now`
/// (or postpone it, e.g. while there is unsaved work). Cheap to poll.
pub fn restart_requested() -> bool {
    unsafe { __relax_restart_requested() != 0 }
}

/// The due restart was asked for without asking the app (`session relaunch anyway=1`). The app
/// restarts at its next safe point without a postponement, as when the person takes the window
/// caption's restart, and its state is still carried over.
pub fn restart_anyway() -> bool {
    unsafe { __relax_restart_requested() == 2 }
}

/// Why the restart is due (the edit and the reason it could not apply in place).
pub fn restart_reason() -> String {
    unsafe {
        let n = __relax_restart_reason(core::ptr::null_mut(), 0);
        let mut v: crate::vec::Vec<u8> = crate::vec::Vec::with_capacity(n);
        let m = __relax_restart_reason(v.as_mut_ptr(), n);
        v.set_len(m.min(n));
        String::from_utf8_lossy(&v).into_owned()
    }
}

/// What live patches changed since a program last asked ([`patched`]).
pub struct Patched {
    /// The source files they changed. The patched fns run the new code at their next call.
    pub files: crate::vec::Vec<String>,
    /// The items whose bodies they changed, by name (`script_mod`, `handle_event`), whatever else
    /// they changed. What the program built from code at run time (makepad's `script_mod!`
    /// designs, evaluated once) it builds again when that code is among them.
    pub bodies: crate::vec::Vec<String>,
    /// What they changed besides bodies: all false when bodies alone.
    pub changed: Changed,
    /// The files the program read that a save changed and that are no compiled input (a level, a
    /// kit, a shader file it loads at run time), absolute and normalized as the program's file
    /// calls reach Relax: told with the save's patch, or alone when it changed no code. A hint:
    /// the program compares what it holds and takes in what differs.
    pub resources: crate::vec::Vec<String>,
}

/// What live patches changed besides fn bodies ([`Patched::changed`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changed {
    /// A const's or a static's value: what code evaluated from it holds the old one.
    pub values: bool,
    /// A type's layout: a field added, removed or retyped.
    pub layouts: bool,
    /// An item added or removed.
    pub items: bool,
    /// How items are declared: an attribute, a `macro_rules!`, a visibility.
    pub declarations: bool,
}

/// What live patches changed since `*seen` (start it at 0; the call advances it).
pub fn patched(seen: &mut u64) -> Patched {
    let text = unsafe {
        let mut v: crate::vec::Vec<u8> = crate::vec::Vec::new();
        loop {
            let n = __relax_patched_files(*seen, v.as_mut_ptr(), v.capacity());
            if n <= v.capacity() {
                v.set_len(n);
                break;
            }
            v.reserve(n);
        }
        String::from_utf8_lossy(&v).into_owned()
    };
    // "<count> <kinds>" (`v` values, `l` layouts, `i` items, `d` declarations, `-` none), a path
    // per line, a tab and an item name per line, a record separator (0x1e) and a resource's path
    // per line
    let mut lines = text.lines();
    let mut changed = Changed::default();
    if let Some((n, kinds)) = lines.next().and_then(|l| l.split_once(' ')) {
        if let Ok(n) = n.parse() { *seen = n; }
        changed = Changed { values: kinds.contains('v'), layouts: kinds.contains('l'), items: kinds.contains('i'), declarations: kinds.contains('d') };
    }
    let mut files = crate::vec::Vec::new();
    let mut items = crate::vec::Vec::new();
    let mut resources = crate::vec::Vec::new();
    for line in lines {
        if let Some(item) = line.strip_prefix('\t') {
            items.push(String::from(item));
        } else if let Some(path) = line.strip_prefix('\u{1e}') {
            resources.push(String::from(path));
        } else {
            files.push(String::from(line));
        }
    }
    Patched { files, bodies: items, changed, resources }
}

/// Restarts the program with `state`, which its fresh run reads with `restored_state`: the
/// process is replaced by a fresh run of the same command line. Returns only on failure.
pub fn restart_now(state: &str) {
    unsafe { __relax_restart_now(state.as_ptr(), state.len()) }
}

/// Part of a live edit did not reach the running program: a value it built from the old code
/// cannot take the new one. The edit counts as a failed hot load (recorded) and the app restarts
/// with its state to apply it.
pub fn hot_load_failed(why: &str) {
    unsafe { __relax_hot_load_failed(why.as_ptr(), why.len()) }
}

/// The state the previous run passed to `restart_now`, if this run is such a restart.
pub fn restored_state() -> Option<String> {
    unsafe {
        let n = __relax_restored_state(core::ptr::null_mut(), 0);
        if n == usize::MAX {
            return None;
        }
        let mut v: crate::vec::Vec<u8> = crate::vec::Vec::with_capacity(n);
        let m = __relax_restored_state(v.as_mut_ptr(), n);
        v.set_len(m.min(n));
        Some(String::from_utf8_lossy(&v).into_owned())
    }
}

/// Sandbox code and data statistics: [twin code bytes installed (append-only: replaced versions
/// stay mapped), image read-only bytes, image read-write bytes, live arenas, unloaded modules'
/// windows (reserved, inaccessible, never reused)].
pub fn sandbox_stats() -> [u64; 5] {
    let mut out = [0u64; 5];
    unsafe { __relax_sb_stats(&mut out) };
    out
}

// ---- used by the wrappers Relax generates for sandboxed modules (not an API)

/// An instance a sandboxed module made (a `Box` of one of its own types, living in its arena):
/// the host holds it opaquely and passes it back to the module's exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inst {
    module: u32,
    addr: u64,
}

impl Inst {
    #[doc(hidden)]
    pub fn __from_box<T>(module: u32, b: crate::boxed::Box<T>) -> Inst {
        Inst { module, addr: crate::boxed::Box::into_raw(b) as u64 }
    }
    #[doc(hidden)]
    pub unsafe fn __get<T>(&self, module: u32) -> &'static T {
        if self.module != module {
            panic!("an instance of one module was passed to another module");
        }
        &*(self.addr as *const T)
    }
    #[doc(hidden)]
    pub unsafe fn __get_mut<T>(&self, module: u32) -> &'static mut T {
        if self.module != module {
            panic!("an instance of one module was passed to another module");
        }
        &mut *(self.addr as *mut T)
    }
}

#[doc(hidden)]
pub struct __SbFrame(());

impl Drop for __SbFrame {
    fn drop(&mut self) {
        unsafe { __relax_sb_leave() }
    }
}

#[doc(hidden)]
pub fn __sb_enter(module: u32) -> __SbFrame {
    match unsafe { __relax_sb_enter(module) } {
        0 => __SbFrame(()),
        1 => panic!("the module was unloaded"),
        _ => panic!("this thread cannot enter the module (it is past its thread-local destructors, or out of memory)"),
    }
}

fn sb_alloca<T>(n: usize) -> *mut T {
    let p = unsafe { __relax_sb_alloca(core::mem::size_of::<T>() * n, core::mem::align_of::<T>()) };
    if p == 0 {
        panic!("an argument does not fit the module's shadow stack");
    }
    p as *mut T
}

#[doc(hidden)]
pub fn __sb_in<T>(x: &T) -> &'static T {
    let p = sb_alloca::<T>(1);
    unsafe {
        core::ptr::copy_nonoverlapping(x as *const T, p, 1);
        &*p
    }
}

#[doc(hidden)]
pub fn __sb_in_mut<T>(x: &T) -> &'static mut T {
    let p = sb_alloca::<T>(1);
    unsafe {
        core::ptr::copy_nonoverlapping(x as *const T, p, 1);
        &mut *p
    }
}

#[doc(hidden)]
pub fn __sb_out<T>(x: &mut T, p: &T) {
    unsafe { core::ptr::copy_nonoverlapping(p as *const T, x as *mut T, 1) }
}

#[doc(hidden)]
pub fn __sb_in_slice<T>(x: &[T]) -> &'static [T] {
    let p = sb_alloca::<T>(x.len().max(1));
    unsafe {
        core::ptr::copy_nonoverlapping(x.as_ptr(), p, x.len());
        core::slice::from_raw_parts(p, x.len())
    }
}

#[doc(hidden)]
pub fn __sb_in_slice_mut<T>(x: &[T]) -> &'static mut [T] {
    let p = sb_alloca::<T>(x.len().max(1));
    unsafe {
        core::ptr::copy_nonoverlapping(x.as_ptr(), p, x.len());
        core::slice::from_raw_parts_mut(p, x.len())
    }
}

#[doc(hidden)]
pub fn __sb_out_slice<T>(x: &mut [T], p: &[T]) {
    let n = if x.len() < p.len() { x.len() } else { p.len() };
    unsafe { core::ptr::copy_nonoverlapping(p.as_ptr(), x.as_mut_ptr(), n) }
}

#[doc(hidden)]
pub fn __sb_in_str(x: &str) -> &'static str {
    unsafe { core::str::from_utf8_unchecked(__sb_in_slice(x.as_bytes())) }
}

/// Runs `f` (a call into a module) contained: a panic, a hardware fault or (with `deadline_ms`
/// > 0) a call that does not return in time ends the call with Err(message) instead of the
/// program. After an Err the module's own state may be partial: treat that instance as failed.
pub fn guard<R>(deadline_ms: u64, f: impl FnOnce() -> R) -> Result<R, String> {
    let t = unsafe { __relax_guard_enter(deadline_ms) };
    let r = crate::panic::catch_unwind(crate::panic::AssertUnwindSafe(f));
    unsafe { __relax_guard_leave(t) };
    r.map_err(|p| {
        if let Some(s) = p.downcast_ref::<&str>() {
            String::from(*s)
        } else if let Some(s) = p.downcast_ref::<String>() {
            s.clone()
        } else {
            String::from("the module call failed (panic, fault or deadline)")
        }
    })
}

/// A deterministic account shared by consecutive or nested module callbacks. Use one
/// `Budget::new(2_000_000, 48 * 1024 * 1024)` for game initialization, then reset to
/// `(500_000, 48 * 1024 * 1024)` once per tick and share it across every callback.
/// Loading compiles source without executing game code; call the init export with the
/// eval budget after `Module::load_source`.
///
/// One fuel unit is one canonical, uninlined, lowered RIR instruction or terminator.
/// Each block pays its full cost before running; an interrupted block is still charged.
/// Calls into trusted host API/runtime/C functions cost 32 units instead of one; work
/// inside a trusted host function is not metered. Confinement and metering instructions
/// are free. Charges are inserted before optimization and retained by both tiers, so
/// tier selection and compilation timing do not change consumption for the same path.
/// A block that cannot be paid for exhausts the remaining balance without executing.
/// These units are compiler-version specific, not native instructions or elapsed time.
///
/// Allocation growth is the increase in the arena heap's high-water address, including
/// size-class rounding and alignment. Free-list reuse costs nothing; freeing does not
/// refund earlier growth. The cap is checked before growing/mapping. Mapping rounds to
/// 16 MiB, so reserved/committed pages and RSS are not the reported growth. The existing
/// module lifetime memory limit also applies. Shadow-stack and compiler memory are not
/// heap growth. Reset starts a new accounting interval without clearing the module heap.
///
/// A run granted unmetered modules (`--allow-unmetered-modules`) meters no module code: fuel is
/// never charged there, so it never ends a call; the allocation cap still applies.
pub struct Budget {
    fuel: u64,
    token: u64,
    marker: core::marker::PhantomData<*mut ()>,
}

impl Budget {
    pub fn new(fuel: u64, alloc_growth_bytes: u64) -> Budget {
        Budget { fuel, token: unsafe { __relax_budget_new(fuel, alloc_growth_bytes) }, marker: core::marker::PhantomData }
    }
    fn data(&self) -> [u64; 4] {
        let mut data = [0u64; 4];
        unsafe { __relax_budget_read(self.token, &mut data); }
        data
    }
    pub fn remaining_fuel(&self) -> u64 { self.data()[0] }
    pub fn consumed_fuel(&self) -> u64 { self.fuel - self.data()[0] }
    pub fn consumed_alloc_growth(&self) -> u64 { self.data()[2] }
    pub fn reset(&mut self, fuel: u64, alloc_growth_bytes: u64) {
        self.fuel = fuel;
        unsafe { __relax_budget_reset(self.token, fuel, alloc_growth_bytes); }
    }
}

impl Drop for Budget { fn drop(&mut self) { unsafe { __relax_budget_drop(self.token); } } }

/// A contained module failure. The module remains loaded; its state may be partial.
/// The host may unload it or call it again with a fresh budget. Consumed values cover
/// the entire account, including earlier callbacks, and remain available on `Budget`.
#[derive(Debug)]
pub enum BudgetError {
    Fuel { consumed: u64 },
    Alloc { consumed: u64, limit: u64 },
    /// Panic, hardware fault, watchdog, invalid module, or another boundary failure.
    Fault(String),
}

/// A Copy capability for a host-owned object, created by `Module::with_host`.
/// It contains an opaque token, never a host pointer. Copies may outlive the scope,
/// but resolving them then returns Err. Handles belong to one module and one thread;
/// another module cannot resolve them. Simultaneous/reentrant mutable resolution fails.
///
/// The supported host API pattern is concrete free functions in an allowed dependency:
/// `pub fn spawn(h: Host<GameCtx>, n: u32) -> bool { h.with(|ctx| { ctx.count += n; }).is_ok() }`.
/// Module exports accept `Host<GameCtx>` by value and call those functions. Only trusted
/// host code may resolve the handle. Raw `&dyn GameApi` and module-side trait dispatch
/// on host objects are not supported; dispatch on a trait object inside the host shim.
pub struct Host<T> {
    id: u64,
    marker: core::marker::PhantomData<*mut T>,
}
impl<T> Copy for Host<T> {}
impl<T> Clone for Host<T> { fn clone(&self) -> Self { *self } }

impl<T> Host<T> {
    /// Resolves a live capability while executing a host API callback for its module.
    /// The mutable reference cannot escape this closure. Errors include stale/wrong
    /// module handles, a reentrant borrow, and a panic/fault in the callback.
    pub fn with<R>(self, f: impl FnOnce(&mut T) -> R) -> Result<R, String> {
        let ty = core::any::type_name::<T>();
        let p = unsafe { __relax_host_acquire(self.id, ty.as_ptr(), ty.len()) };
        if p == 0 { return Err(String::from("host handle is stale, foreign, or already borrowed")); }
        let r = guard(0, || f(unsafe { &mut *(p as *mut T) }));
        unsafe { __relax_host_release(self.id) };
        r
    }
}

#[doc(hidden)]
pub fn __sb_string(s: String) -> String {
    let s = core::mem::ManuallyDrop::new(s);
    let n = s.len();
    let mut v = crate::vec::Vec::with_capacity(n);
    if unsafe { __relax_sb_string_copy(s.as_ptr() as u64, n as u64, v.as_mut_ptr()) } == 0 {
        panic!("invalid sandbox string result");
    }
    unsafe { v.set_len(n); }
    String::from_utf8(v).expect("invalid sandbox string UTF-8")
}

fn last_error() -> String {
    unsafe {
        let n = __relax_module_error(core::ptr::null_mut(), 0);
        let mut v: crate::vec::Vec<u8> = crate::vec::Vec::with_capacity(n);
        let m = __relax_module_error(v.as_mut_ptr(), n);
        v.set_len(m.min(n));
        String::from_utf8_lossy(&v).into_owned()
    }
}

/// How an edit of a module applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    /// patched in place: exports keep their addresses and run the new code
    Patched,
    /// the edit changes layouts or the item set: unload the module and load the new text
    NeedsReload,
}

/// A module stream's hold ([`Module::hold_stream`]); dropping it releases the stream.
pub struct StreamHold(u64);

impl Drop for StreamHold {
    fn drop(&mut self) {
        // (a module unloaded meanwhile has no stream left to release)
        unsafe { __relax_module_stream_hold(self.0, 0) };
    }
}

/// The result of feeding a module's whole source so far.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// Patched in place; `kept` items still have their previous version.
    Applied { kept: usize },
    /// No new complete, valid item applied; the running code is retained.
    Incomplete,
    /// The item set or layouts changed in a way that requires a fresh module load.
    NeedsReload,
    /// Coalesced within 16 ms; the next call or live watcher drains the latest text.
    Pending,
}

impl core::fmt::Debug for Stream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Stream::Applied { kept } => f.debug_struct("Applied").field("kept", kept).finish(),
            Stream::Incomplete => f.write_str("Incomplete"),
            Stream::NeedsReload => f.write_str("NeedsReload"),
            Stream::Pending => f.write_str("Pending"),
        }
    }
}

/// A sandboxed run-time Rust module for an app's own AI-generated code.
/// Apart from the permitted standard library, it sees only the crates supplied as `deps`.
/// Loading, replacing and streaming all enforce the same sandbox restrictions.
/// Use `get` to take typed exports, and `guard` to contain faults or deadlines when calling
/// them. This is a handle: after `unload`, handle operations fail rather than dangle.
/// Stream whole source prefixes with `load_stream` / `stream`, then validate the final text
/// with `finish_stream`. Complete top-level items apply independently; incomplete items
/// retain their last applied version, including cuts inside tokens or function bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Module(u64);

/// A panic of a module's code marks the module's own std, not this one, and can unwind through
/// host frames that hold a lock: from the first load on, locks ask the runtime (sys::rt).
fn foreign_unwinds() {
    #[cfg(not(any(relax_web, relax_standalone)))]
    crate::sys::rt::foreign_unwinds();
}

impl Module {
    /// Calls typed exports under a shared instruction/allocation account. Each export
    /// entry loads the remaining balance, and normal exits, panics, faults and watchdog
    /// recovery write consumption back. Several `call_with` calls may share one budget,
    /// or one closure may invoke several exports. Nested callbacks to the same module
    /// also charge active outer accounts. Other modules need their own accounts.
    ///
    /// `guard(deadline_ms, || module.call_with(&mut budget, || tick(api)))` adds a wall
    /// clock safety net. Budget checks are deterministic and do not depend on a deadline.
    /// Calls without a Budget retain the process-configured per-entry limits.
    /// `String` and `Result<T, String>` export results (T is Copy plain host data) are
    /// copied into host-owned storage and survive unloading; arena strings are freed.
    pub fn call_with<R>(&self, budget: &mut Budget, f: impl FnOnce() -> R) -> Result<R, BudgetError> {
        if unsafe { __relax_budget_enter(self.0, budget.token) } != 0 {
            return Err(BudgetError::Fault(String::from("the sandboxed module was unloaded or is invalid")));
        }
        let r = guard(0, f);
        unsafe { __relax_budget_leave() };
        let data = budget.data();
        match data[3] {
            1 => Err(BudgetError::Fuel { consumed: budget.consumed_fuel() }),
            2 => Err(BudgetError::Alloc { consumed: data[2], limit: data[1] }),
            _ => r.map_err(BudgetError::Fault),
        }
    }

    /// Lends `object` to this module for the duration of `f`. Callbacks receive a Copy
    /// `Host<T>`; the registry invalidates every copy on return, panic or guard recovery.
    /// The host keeps ownership and cannot access `object` while it is lent.
    pub fn with_host<T, R>(&self, object: &mut T, f: impl FnOnce(Host<T>) -> R) -> Result<R, String> {
        let ty = core::any::type_name::<T>();
        let id = unsafe { __relax_host_new(self.0, object as *mut T as u64, ty.as_ptr(), ty.len()) };
        if id == 0 { return Err(String::from("the sandboxed module was unloaded or is invalid")); }
        let r = guard(0, || f(Host { id, marker: core::marker::PhantomData }));
        unsafe { __relax_host_drop(id) };
        r
    }

    /// Loads `path` as crate `name`, depending on the running program's crates `deps`.
    pub fn load(name: &str, path: &str, deps: &[&str]) -> Result<Module, String> {
        let mut d = String::new();
        for x in deps {
            d.push_str(x);
            d.push('\n');
        }
        foreign_unwinds();
        let h = unsafe { __relax_module_load(name.as_ptr(), name.len(), path.as_ptr(), path.len(), d.as_ptr(), d.len()) };
        if h == 0 {
            Err(last_error())
        } else {
            Ok(Module(h))
        }
    }

    /// Loads source text as crate `name`; `path` names it in errors and positions (an embedded
    /// preset, a user or AI edit held in memory). Sources use relaxed Rust.
    pub fn load_source(name: &str, path: &str, src: &str, deps: &[&str]) -> Result<Module, String> {
        let mut d = String::new();
        for x in deps {
            d.push_str(x);
            d.push('\n');
        }
        foreign_unwinds();
        let h = unsafe { __relax_module_load_src(name.as_ptr(), name.len(), path.as_ptr(), path.len(), src.as_ptr(), src.len(), d.as_ptr(), d.len()) };
        if h == 0 {
            Err(last_error())
        } else {
            Ok(Module(h))
        }
    }

    /// Loads the complete top-level items of `text_so_far`, or an empty module if none are
    /// complete yet. `path` names diagnostics; `deps` grants access to those crates only,
    /// alongside the permitted standard library. Incomplete tokens and bodies never run.
    /// Complete items must type-check together and obey the sandbox, as with `load_source`.
    /// Later prefixes can add exports through `stream`; call `finish_stream` at the end.
    pub fn load_stream(name: &str, path: &str, text_so_far: &str, deps: &[&str]) -> Result<Module, String> {
        let mut d = String::new();
        for x in deps {
            d.push_str(x);
            d.push('\n');
        }
        foreign_unwinds();
        let h = unsafe { __relax_module_load_stream(name.as_ptr(), name.len(), path.as_ptr(), path.len(), text_so_far.as_ptr(), text_so_far.len(), d.as_ptr(), d.len()) };
        if h == 0 { Err(last_error()) } else { Ok(Module(h)) }
    }

    /// Feeds the module's whole source so far (not a delta). Each complete top-level item
    /// applies independently; cut tokens, incomplete bodies and invalid items keep their
    /// last applied version. Missing items in a prefix are never deleted.
    /// Calls within 16 ms coalesce; feed again or run with the live watcher to drain them.
    /// Source errors are quiet until a roughly one-second stall (no new text and no feed for a
    /// second; reported by the watcher)
    /// or `finish_stream`; `Err` here indicates an invalid handle, not unfinished source.
    /// `&str` cannot split a UTF-8 character: buffer incomplete bytes before calling.
    pub fn stream(&self, text: &str) -> Result<Stream, String> {
        let mut kept = 0;
        match unsafe { __relax_module_stream(self.0, text.as_ptr(), text.len(), &mut kept) } {
            0 => Ok(Stream::Applied { kept }),
            1 => Ok(Stream::Incomplete),
            2 => Ok(Stream::NeedsReload),
            3 => Ok(Stream::Pending),
            _ => Err(last_error()),
        }
    }

    /// Blocks until the live watcher has nothing left of this module's stream: the newest
    /// coalesced prefix (a `Stream::Pending` feed) applied and, once the text stopped changing,
    /// its stall reported (about a second after the last change and feed). Returns at once when no
    /// stream is open (none fed, or `finish_stream` ended it). `Err` when nothing would settle
    /// it: the run has no live watcher (feed the text again instead), or the module was unloaded.
    pub fn stream_settled(&self) -> Result<(), String> {
        match unsafe { __relax_module_stream_settled(self.0) } {
            0 => Ok(()),
            _ => Err(last_error()),
        }
    }

    /// Holds this module's stream until the returned guard drops: each `stream` call only keeps
    /// its text as the newest pending one and returns `Stream::Pending`, and the live watcher
    /// neither feeds nor reports it (a burst of text that should land as one edit, or not while
    /// the app is in the middle of something). On release the watcher, or the next feed, applies
    /// the newest text. `finish_stream` and `unload` end the stream and its hold;
    /// `stream_settled` on a held stream with a pending text is `Err`.
    pub fn hold_stream(&self) -> Result<StreamHold, String> {
        match unsafe { __relax_module_stream_hold(self.0, 1) } {
            0 => Ok(StreamHold(self.0)),
            _ => Err(last_error()),
        }
    }

    /// Ends streaming and applies the full text as a normal `replace` transaction, without
    /// coalescing or retaining omitted items. Errors include source positions and leave the
    /// running version intact. Pending prefixes are discarded even if the final text fails.
    pub fn finish_stream(&self, text: &str) -> Result<Edit, String> {
        self.replace(text)
    }

    /// Export `name` as fn-pointer type `F` (checked against the export's signature).
    pub fn get<F: Copy + 'static>(&self, name: &str) -> Result<F, String> {
        let ty = core::any::type_name::<F>();
        if core::mem::size_of::<F>() != core::mem::size_of::<usize>() {
            return Err(crate::format!("`{}` is not a fn pointer type", ty));
        }
        let a = unsafe { __relax_module_get(self.0, name.as_ptr(), name.len(), ty.as_ptr(), ty.len()) };
        if a == 0 {
            return Err(last_error());
        }
        Ok(unsafe { core::mem::transmute_copy::<usize, F>(&(a as usize)) })
    }

    /// Applies a new text of the module (one transaction; nothing changes on an error).
    pub fn replace(&self, src: &str) -> Result<Edit, String> {
        match unsafe { __relax_module_replace(self.0, src.as_ptr(), src.len()) } {
            0 => Ok(Edit::Patched),
            2 => Ok(Edit::NeedsReload),
            _ => Err(last_error()),
        }
    }

    /// Unloads the module: its names leave the program; fn pointers taken from it keep their
    /// code (calling them is the caller's choice), the handle fails from now on.
    pub fn unload(self) {
        unsafe { __relax_module_unload(self.0) }
    }
}

/// Relax-only: the API of makepad inspect's injected probes (a probe is a fn an agent loads into the
/// running program at a hook point: `makepad inspect <app> probe add <fn|file:line> <probe.rs>`).
/// Everything is recorded for the probe that runs on this thread now; outside a probe the calls
/// do nothing.
pub mod probe {
    use crate::fmt::Debug;

    extern "C" {
        fn __relax_probe_emit(line: u32, text: *const u8, len: usize);
        fn __relax_probe_count(key: *const u8, klen: usize);
        fn __relax_probe_hist(key: *const u8, klen: usize, x: f64);
        fn __relax_probe_sample(key: *const u8, klen: usize, text: *const u8, len: usize, keep: usize);
        fn __relax_probe_pause();
        fn __relax_probe_result(tag: u32, text: *const u8, len: usize);
    }

    /// makepad inspect `eval`: the value's type and `{:#?}` are the answer.
    #[doc(hidden)]
    pub fn __eval<T: ?Sized + Debug>(v: &T) {
        let t = crate::any::type_name::<T>();
        unsafe { __relax_probe_result(0, t.as_ptr(), t.len()) }
        let s = crate::format!("{:#?}", v);
        unsafe { __relax_probe_result(1, s.as_ptr(), s.len()) }
    }

    /// makepad inspect `eval` of a value that is not Debug: its type, size, address and first bytes.
    #[doc(hidden)]
    pub fn __eval_raw<T: ?Sized>(v: &T) {
        let t = crate::any::type_name::<T>();
        unsafe { __relax_probe_result(0, t.as_ptr(), t.len()) }
        let n = crate::mem::size_of_val(v);
        let p = v as *const T as *const u8;
        let bytes = unsafe { crate::slice::from_raw_parts(p, n.min(256)) };
        let mut s = crate::format!("{} bytes at {:p}:", n, p);
        for b in bytes {
            s.push_str(&crate::format!(" {:02x}", b));
        }
        unsafe { __relax_probe_result(1, s.as_ptr(), s.len()) }
    }

    /// Sends `v` (its Debug form) to the agent as one `probe` event (rate-limited) and keeps it
    /// in the probe's recent values (`probe read`), named by the emit's own expression: the
    /// elements of `emit((dist, config.near))` are the columns `dist`, `config.near`.
    #[track_caller]
    pub fn emit<T: Debug>(v: T) {
        let line = crate::panic::Location::caller().line();
        let s = crate::format!("{:?}", v);
        unsafe { __relax_probe_emit(line, s.as_ptr(), s.len()) }
    }

    /// Counts one hit under `key`.
    pub fn count(key: &str) {
        unsafe { __relax_probe_count(key.as_ptr(), key.len()) }
    }

    /// Adds `x` to the histogram `key` (count, min, max, mean, log2 buckets).
    pub fn hist(key: &str, x: f64) {
        unsafe { __relax_probe_hist(key.as_ptr(), key.len(), x) }
    }

    /// Keeps a uniform sample of at most `keep` values (Debug forms) under `key`.
    pub fn sample<T: Debug>(key: &str, v: T, keep: usize) {
        let s = crate::format!("{:?}", v);
        unsafe { __relax_probe_sample(key.as_ptr(), key.len(), s.as_ptr(), s.len(), keep) }
    }

    /// Parks this thread here as a breakpoint (an agent continues it): a conditional breakpoint
    /// is `if cond { probe::pause() }`.
    pub fn pause() {
        unsafe { __relax_probe_pause() }
    }
}
