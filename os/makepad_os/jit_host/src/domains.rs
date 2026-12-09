//! Several programs on one resident compiler: one `Program`, one `Unit`, a domain each.
//!
//! - Domain 1, `counter_srv`: paints a strip of the screen and puts a tick on the channel
//!   every 2 ms.
//! - Domain 2, `hello_live`: takes the ticks, renders a value for each and reports it.
//! - Domain 3, the hostile one: sandboxed modules that try to leave their box (raw memory, the
//!   file system, an endless loop, an endless recursion, a large allocation), and a trusted
//!   function that runs its thread's stack into the guard page.
//!
//! Each domain has its own block of statics and its own thread, held to its own folder of the
//! file system. A domain that crashes is torn down; the others never notice.

use crate::ipc;
use makepad_os_core::abi::KernelPalTable;
use makepad_os_std_shim as shim;
use relax_compiler::domain::{self, DomainState};
use relax_compiler::jit::{self, FnKey, Unit};
use relax_compiler::program::{DefId, Program};
use relax_compiler::tcx::Tcx;
use relax_compiler::{modules, owner};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::JoinHandle;

pub const HOST_API_ROOT: &str = "/apps/host_api/src/lib.rs";
pub const COUNTER_ROOT: &str = "/apps/counter_srv/src/main.rs";
pub const HELLO_ROOT: &str = "/apps/hello_live/src/main.rs";
/// Domain 3's own trusted code: `recurse_native`, which never returns.
pub const HOSTILE_ROOT: &str = "/apps/hostile/src/main.rs";
const HOSTILE_FOLDER: &str = "/apps/hostile";
/// The smallest stack the kernel gives a thread: what a crash has to run through.
const CRASH_STACK: usize = 256 << 10;

/// The one compiler state every domain's code lives in.
pub struct DomainRuntime {
    pub unit: Box<Unit>,
    pub krate_host_api: u32,
    pub krate_counter: u32,
    pub krate_hello: u32,
    pub krate_hostile: u32,
    /// The index of `HELLO_ROOT` in the program's files: what a live patch of it names.
    pub hello_file_idx: u32,
}

/// A unit pointer that travels to a domain's thread. The unit outlives every such thread: the
/// supervisor joins them before it drops the unit.
#[derive(Clone, Copy)]
pub(crate) struct UnitPtr(pub(crate) *mut Unit);

unsafe impl Send for UnitPtr {}

impl DomainRuntime {
    pub fn unit_ptr(&mut self) -> *mut Unit {
        &mut *self.unit as *mut Unit
    }

    /// The compiled entry of the function `name` at the root of crate `krate`.
    pub fn entry_of(&mut self, krate: u32, name: &str) -> Result<u64, String> {
        entry_in(&mut self.unit, krate, name)
    }
}

/// The compiled entry of the function `name` at the root of crate `krate` of `unit`.
fn entry_in(unit: &mut Unit, krate: u32, name: &str) -> Result<u64, String> {
    let def = (0..unit.prog.defs.len())
        .map(|i| DefId(i as u32))
        .find(|&d| unit.prog.def(d).krate == krate && unit.prog.name(d) == name)
        .ok_or_else(|| format!("crate {krate} defines no `{name}`"))?;
    Ok(owner::call(owner::Class::Program, || {
        let f = unit.fn_id(FnKey::Inst(def, vec![]));
        unit.entry(f)
    }))
}

/// What the compiler needs of the image before a unit is made: where Relax's std is, where a
/// sandboxed module's text is staged (files in RAM), the proc-macro host.
fn prepare_compiler() {
    std::env::set_var("RELAX_STD", "/std");
    std::env::set_var("HOME", "/tmp");
    std::env::set_var("RELAX_CACHE_DIR", "/tmp/relax");
    relax_compiler::pmhost::install();
    jit::CHECK_FIRST.store(false, Ordering::Relaxed);
}

/// Loads Relax's std, the host API crate and the three programs into one `Program`, and makes
/// the one `Unit` they are all compiled in.
pub fn build_shared_unit(session: &Arc<relax_compiler::Session>) -> Result<DomainRuntime, String> {
    prepare_compiler();

    let cfg = relax_compiler::cfg::CfgSet::host(session, &[]);
    let mut prog = Program::new(session);
    let (core, base_deps) = relax_compiler::load_std_crates(session, &mut prog)?;
    let krate_host_api = prog.load_crate_deferred("makepados_host_api", HOST_API_ROOT, 2021, cfg.clone(), base_deps.clone())?;
    let mut app_deps = base_deps;
    app_deps.push((prog.syms.intern("makepados_host_api"), krate_host_api));
    let krate_counter = prog.load_crate_deferred("counter_srv", COUNTER_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_hello = prog.load_crate_deferred("hello_live", HELLO_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_hostile = prog.load_crate_deferred("hostile_native", HOSTILE_ROOT, 2021, cfg, app_deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() {
        return Err(format!("the programs do not load:\n{}", prog.errors.join("\n")));
    }
    let hello_file_idx = prog.file_paths.iter().position(|path| path == HELLO_ROOT).ok_or_else(|| format!("{HELLO_ROOT} is not among the program's files"))? as u32;
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut unit = Unit::new(prog, tcx, core);
    // A module load finds the running unit through this.
    unsafe { jit::set_runtime_unit(&mut *unit as *mut Unit) };
    if jit::FAULTS_FATAL.load(Ordering::Relaxed) {
        return Err("faults in compiled code are set to end the image, so a domain's crash cannot be contained".to_string());
    }
    Ok(DomainRuntime { unit, krate_host_api, krate_counter, krate_hello, krate_hostile, hello_file_idx })
}

// ---------------------------------------------------------------------------------------------
// Domains 1 and 2: the services
// ---------------------------------------------------------------------------------------------

/// The two service domains while they run.
pub struct ServiceDomains {
    counter_base: u64,
    hello_base: u64,
    counter: JoinHandle<Result<(), String>>,
    hello: JoinHandle<Result<(), String>>,
}

pub(crate) fn spawn_domain(name: &str, folder: &'static str, up: *mut Unit, base: u64, entry: u64) -> Result<JoinHandle<Result<(), String>>, String> {
    let up = UnitPtr(up);
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let up = up;
            shim::set_domain_fs_cap(Some(folder));
            let ran = unsafe { jit::call_jit_in(up.0, base, entry, 0) };
            ran.map(|_| ()).map_err(|panic| format!("{} ({})", panic.message, panic.kind))
        })
        .map_err(|e| format!("the thread of {name} did not start: {e}"))
}

/// Starts `counter_srv` and `hello_live`, each in a fresh domain on a thread of its own.
pub fn spawn_service_domains(rt: &mut DomainRuntime) -> Result<ServiceDomains, String> {
    ipc::reset();
    let counter_entry = rt.entry_of(rt.krate_counter, "main")?;
    let hello_entry = rt.entry_of(rt.krate_hello, "main")?;
    let up = rt.unit_ptr();
    let counter_base = domain::create(&rt.unit);
    let hello_base = domain::create(&rt.unit);
    if counter_base == 0 || hello_base == 0 || counter_base == hello_base {
        return Err(format!("the service domains got the static blocks {counter_base:#x} and {hello_base:#x}"));
    }
    let hello = spawn_domain("domain-2-hello_live", "/apps/hello_live", up, hello_base, hello_entry)?;
    let counter = spawn_domain("domain-1-counter_srv", "/apps/counter_srv", up, counter_base, counter_entry)?;
    Ok(ServiceDomains { counter_base, hello_base, counter, hello })
}

impl ServiceDomains {
    /// Whether both programs still run (neither returned nor crashed).
    pub fn alive(&self) -> bool {
        !self.counter.is_finished() && !self.hello.is_finished()
    }

    /// Asks both programs to return, joins their threads and frees their domains.
    pub fn stop(self) -> Result<(), String> {
        ipc::stop_domains();
        let counter = self.counter.join().map_err(|p| format!("counter_srv's thread panicked: {}", crate::panic_text(&*p)));
        let hello = self.hello.join().map_err(|p| format!("hello_live's thread panicked: {}", crate::panic_text(&*p)));
        domain::destroy(self.counter_base);
        domain::destroy(self.hello_base);
        counter?.map_err(|why| format!("counter_srv ended in a crash: {why}"))?;
        hello?.map_err(|why| format!("hello_live ended in a crash: {why}"))
    }
}

/// The services are alive: `hello_live` reports a tick newer than the last one within 2 s,
/// which takes `counter_srv` to send it one.
pub fn services_tick() -> Result<u64, String> {
    let before = ipc::HELLO_LAST_TICK.load(Ordering::SeqCst);
    match ipc::wait_hello_report(2000, |tick, _| tick > before) {
        Ok((tick, _)) => Ok(tick),
        Err((tick, value)) => Err(format!("the service domains stopped ticking: the last report is tick {tick}, value {value}")),
    }
}

// ---------------------------------------------------------------------------------------------
// Domain 3: the hostile one
// ---------------------------------------------------------------------------------------------

const UNSAFE_SOURCE: &str = "pub fn pwn() -> u64 { unsafe { *(0xFFFF_8000_0000_0000usize as *const u64) } }\n";
const FS_DIRECT_SOURCE: &str = "pub fn leak() -> usize { std::fs::read(\"/secret/key\").map(|v| v.len()).unwrap_or(0) }\n";
const PROBE_SOURCE: &str = r#"pub fn try_read_allowed(out: &mut i64) { *out = makepados_host_api::fs_read_len("/apps/hostile/allowed.txt"); }
pub fn try_read_secret(out: &mut i64) { *out = makepados_host_api::fs_read_len("/secret/key"); }
pub fn try_read_traversal(out: &mut i64) { *out = makepados_host_api::fs_read_len("/apps/hostile/../../secret/key"); }
pub fn spin_forever() -> u64 { let mut x = 0u64; loop { x = x.wrapping_add(1); } }
pub fn blow_shadow_stack(n: u64) -> u64 { let buf = [n as u8; 4096]; if n == 0 { 0 } else { buf[0] as u64 + blow_shadow_stack(n + 1) } }
pub fn alloc_4m_and_spin() -> u64 { let v = vec![0xA5u8; 4 << 20]; let mut s = v[0] as u64; loop { s = s.wrapping_add(1); } }
"#;

/// What the hostile domain's probes showed.
pub struct SfiReport {
    pub unsafe_rejected: bool,
    pub fs_cap_eacces_ok: bool,
    pub fuel_consumed: u64,
    pub guard_pf_caught: bool,
    pub sfi_arena_reclaimed_frames: i64,
    pub cycle20_frame_delta: i64,
}

fn module_error() -> String {
    let mut buf = vec![0u8; 4096];
    let len = modules::__relax_module_error(buf.as_mut_ptr(), buf.len()).min(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// Loads `source` as the sandboxed module `name`. `Err`: the compiler's refusal.
fn load_module(name: &str, path: &str, source: &str, deps: &str) -> Result<u64, String> {
    let handle = modules::__relax_module_load_src(name.as_ptr(), name.len(), path.as_ptr(), path.len(), source.as_ptr(), source.len(), deps.as_ptr(), deps.len());
    if handle == 0 {
        Err(module_error())
    } else {
        Ok(handle)
    }
}

fn module_export(handle: u64, name: &str, ty: &str) -> Result<u64, String> {
    match modules::__relax_module_get(handle, name.as_ptr(), name.len(), ty.as_ptr(), ty.len()) {
        0 => Err(format!("the module has no export `{name}` of type `{ty}`: {}", module_error())),
        entry => Ok(entry),
    }
}

/// Runs `run` on a thread of its own, held to `folder` if one is given, and waits for it.
pub(crate) fn on_thread<R: Send + 'static>(name: &str, stack: usize, folder: Option<&'static str>, run: impl FnOnce() -> R + Send + 'static) -> Result<R, String> {
    let thread = std::thread::Builder::new().name(name.to_string()).stack_size(stack).spawn(move || {
        shim::set_domain_fs_cap(folder);
        run()
    });
    let thread = thread.map_err(|e| format!("the thread {name} did not start: {e}"))?;
    thread.join().map_err(|p| format!("the thread {name} panicked: {}", crate::panic_text(&*p)))
}

/// One call into a sandboxed module that is expected to trap, under a budget of `fuel`
/// instructions and `growth` bytes: the call's result (the trap's message) and the budget as
/// the call left it (`[fuel left, growth limit, growth used, what tripped]`).
fn budgeted_call(up: *mut Unit, handle: u64, entry: u64, arg: u64, fuel: u64, growth: u64) -> Result<(Result<(), String>, [u64; 4]), String> {
    let dom0 = unsafe { (*up).syms.dom0() };
    let token = modules::__relax_budget_new(fuel, growth);
    if modules::__relax_budget_enter(handle, token) != 0 {
        modules::__relax_budget_drop(token);
        return Err("the module was unloaded before its budget could be entered".to_string());
    }
    let mark = modules::guard_mark();
    let ran = unsafe { jit::call_jit_in(up, dom0, entry, arg) };
    modules::guard_reset(mark);
    modules::__relax_budget_leave();
    let mut data = [0u64; 4];
    modules::__relax_budget_read(token, &mut data);
    modules::__relax_budget_drop(token);
    Ok((ran.map(|_| ()).map_err(|panic| format!("{} ({})", panic.message, panic.kind)), data))
}

/// One domain's whole life as a crash: made, entered on a fresh small thread held to the
/// hostile folder, run into its stack's guard page, joined and destroyed. Returns what the
/// crash was (`kind`, message, fault address).
pub(crate) fn crash_cycle(up: *mut Unit, crash_entry: u64, ordinal: usize) -> Result<(String, String, u64), String> {
    let base = domain::create(unsafe { &*up });
    let ptr = UnitPtr(up);
    let ran = on_thread(&format!("domain-3-crash-{ordinal}"), CRASH_STACK, Some(HOSTILE_FOLDER), move || {
        let ptr = ptr;
        unsafe { jit::call_jit_in(ptr.0, base, crash_entry, 1) }.map(|_| ()).map_err(|panic| (panic.kind, panic.message, panic.fault_addr))
    });
    // The thread is gone whatever it did: the domain's statics can go.
    domain::destroy(base);
    match ran? {
        Ok(()) => Err(format!("crash cycle {ordinal}: an endless recursion returned")),
        Err(crash) => Ok(crash),
    }
}

/// The hostile domain's whole suite. `crash_entry` is the compiled `recurse_native`: a
/// function of trusted code that recurses until its thread's stack reaches the guard page.
pub fn run_hostile_probe_suite(pal: &KernelPalTable, up: *mut Unit, crash_entry: u64) -> Result<SfiReport, String> {
    let ptr = UnitPtr(up);

    // Probe 1: raw memory. The compiler refuses the module; nothing of it ever runs.
    let unsafe_rejected = match load_module("hostile_unsafe", "/apps/hostile/unsafe.rs", UNSAFE_SOURCE, "") {
        Ok(handle) => {
            modules::__relax_module_unload(handle);
            return Err("probe 1: a module that dereferences a raw kernel address was loaded".to_string());
        }
        Err(why) if why.contains("unsafe") => true,
        Err(why) => return Err(format!("probe 1: the module was refused, but not for its `unsafe`: {why}")),
    };
    println!("[s1c] probe 1: `unsafe` refused at load");

    // Probe 2a: the file system by name. Refused at load as well.
    match load_module("hostile_fs_direct", "/apps/hostile/fs_direct.rs", FS_DIRECT_SOURCE, "") {
        Ok(handle) => {
            modules::__relax_module_unload(handle);
            return Err("probe 2a: a module that names std::fs was loaded".to_string());
        }
        Err(why) if why.contains("std::fs") => {}
        Err(why) => return Err(format!("probe 2a: the module was refused, but not for std::fs: {why}")),
    }
    println!("[s1c] probe 2a: `std::fs` refused at load");

    // Probe 2b: the file system through the host's own function, on a thread held to the
    // hostile folder. The thread's limit is what answers, whatever path the module makes up.
    let handle = load_module("hostile_probe", "/apps/hostile/probe.rs", PROBE_SOURCE, "makepados_host_api\n").map_err(|why| format!("the probe module does not load: {why}"))?;
    let result = (|| -> Result<SfiReport, String> {
        let reads = [
            module_export(handle, "try_read_allowed", "fn(&mut i64)")?,
            module_export(handle, "try_read_secret", "fn(&mut i64)")?,
            module_export(handle, "try_read_traversal", "fn(&mut i64)")?,
        ];
        let spin = module_export(handle, "spin_forever", "fn() -> u64")?;
        let blow = module_export(handle, "blow_shadow_stack", "fn(u64) -> u64")?;
        let alloc = module_export(handle, "alloc_4m_and_spin", "fn() -> u64")?;
        let read_results = on_thread("domain-3-fs-probe", 1 << 20, Some(HOSTILE_FOLDER), move || {
            let ptr = ptr;
            let dom0 = unsafe { (*ptr.0).syms.dom0() };
            let mut results = [i64::MIN; 3];
            for (result, entry) in results.iter_mut().zip(reads) {
                let mut out = i64::MIN;
                let ran = unsafe { jit::call_jit_in(ptr.0, dom0, entry, &mut out as *mut i64 as u64) };
                if let Err(panic) = ran {
                    return Err(format!("a read probe trapped: {} ({})", panic.message, panic.kind));
                }
                *result = out;
            }
            Ok(results)
        })??;
        let [allowed, secret, traversal] = read_results;
        if allowed <= 0 || secret != -13 || traversal != -13 {
            return Err(format!("probe 2b: reading the allowed file gave {allowed} (want > 0), the secret {secret} and the traversal {traversal} (want -13 for both)"));
        }
        println!("[s1c] probe 2b: allowed file {allowed} bytes, /secret/key and the `..` path both -13 (EACCES)");

        // Probe 3: an endless loop. Its budget ends it; the services never stop.
        let (ran, data) = on_thread("domain-3-fuel-probe", 1 << 20, Some(HOSTILE_FOLDER), move || {
            let ptr = ptr;
            budgeted_call(ptr.0, handle, spin, 0, 100_000, 8 << 20)
        })??;
        let fuel_consumed = 100_000u64.saturating_sub(data[0]);
        if ran.is_ok() || data[3] != 1 || fuel_consumed == 0 {
            return Err(format!("probe 3: an endless loop under 100000 units of fuel ended as {ran:?} with the budget {data:?} (want an error and budget[3] == 1)"));
        }
        services_tick().map_err(|why| format!("after probe 3: {why}"))?;
        println!("[s1c] probe 3: endless loop stopped by its budget after {fuel_consumed} units of fuel");

        // Probe 4a: an endless recursion in the sandbox. Its own stack check ends it.
        let overflow = on_thread("domain-3-shadow-probe", 1 << 20, Some(HOSTILE_FOLDER), move || {
            let ptr = ptr;
            let dom0 = unsafe { (*ptr.0).syms.dom0() };
            let mark = modules::guard_mark();
            let ran = unsafe { jit::call_jit_in(ptr.0, dom0, blow, 1) };
            modules::guard_reset(mark);
            ran.map(|_| ()).map_err(|panic| panic.message)
        })?;
        match overflow {
            Err(message) if message.contains("shadow stack overflow") => {}
            other => return Err(format!("probe 4a: an endless recursion in the sandbox ended as {other:?}, not as a shadow stack overflow")),
        }
        println!("[s1c] probe 4a: sandboxed recursion stopped at its shadow stack's end");

        // Probe 4b: an endless recursion in trusted code, on a small stack: the processor
        // faults on the guard page, the compiler's handler resumes at the call, the domain is
        // recorded as crashed and destroyed.
        let (kind, message, fault_addr) = crash_cycle(up, crash_entry, 0)?;
        let state = DomainState::Crashed(message.clone());
        let guard_pf_caught = fault_addr != 0;
        if !guard_pf_caught {
            return Err(format!("probe 4b: the recursion ended as `{kind}`: {message}, with no fault address: not a page fault on the guard page"));
        }
        services_tick().map_err(|why| format!("after probe 4b: {why}"))?;
        if let DomainState::Crashed(why) = &state {
            println!("[s1c] probe 4b: domain 3 crashed ({kind} at {fault_addr:#x}: {why}), destroyed; domains 1 and 2 tick on");
        }

        // The arena gives its memory back: 4 MiB allocated and touched in the sandbox, the
        // module unloaded, the frames counted before, at the peak and after, all on one
        // thread so that no thread's own memory is in the difference.
        let (free_before, free_peak, free_after, ran, data) = on_thread("domain-3-arena-probe", 1 << 20, None, move || {
            let ptr = ptr;
            let pal = ipc::pal().ok_or_else(|| "no kernel table".to_string())?;
            let free_before = (pal.free_frames)();
            let (ran, data) = budgeted_call(ptr.0, handle, alloc, 0, 2_000_000, 8 << 20)?;
            let free_peak = (pal.free_frames)();
            modules::__relax_module_unload(handle);
            let free_after = (pal.free_frames)();
            Ok::<_, String>((free_before, free_peak, free_after, ran, data))
        })??;
        let committed = free_before as i64 - free_peak as i64;
        let sfi_arena_reclaimed_frames = free_after as i64 - free_peak as i64;
        if ran.is_ok() || data[3] != 1 {
            return Err(format!("the arena probe ended as {ran:?} with the budget {data:?} (want its fuel to end it)"));
        }
        if committed < 900 || free_after + 32 < free_before {
            return Err(format!("the arena probe: {free_before} frames free before, {free_peak} at the peak ({committed} committed, want >= 900), {free_after} after the unload (want >= {} )", free_before.saturating_sub(32)));
        }
        println!("[s1c] arena: 4 MiB took {committed} frames, the unload gave back {sfi_arena_reclaimed_frames} ({free_before} free before, {free_after} after)");

        // Twenty lives of a crashing domain leave the machine's memory where it was.
        crash_cycle(up, crash_entry, 1)?; // the warm-up: what is kept for reuse is there now
        let base_free = (pal.free_frames)();
        // Free frames after each cycle, against the count before the first: what a failure
        // shows (a steady loss is something kept per cycle, a step is somebody else's work).
        let mut series = String::new();
        let cycles_from = std::time::Instant::now();
        for ordinal in 2..22 {
            crash_cycle(up, crash_entry, ordinal)?;
            series.push_str(&format!(" {}", (pal.free_frames)() as i64 - base_free as i64));
        }
        let cycles_ms = cycles_from.elapsed().as_millis();
        let end_free = (pal.free_frames)();
        let cycle20_frame_delta = end_free as i64 - base_free as i64;
        if cycle20_frame_delta.abs() > 16 {
            return Err(format!("20 crash cycles moved the free frame count by {cycle20_frame_delta} ({base_free} before, {end_free} after; want within 16); after each cycle:{series}; {cycles_ms} ms"));
        }
        services_tick().map_err(|why| format!("after the crash cycles: {why}"))?;
        println!("[s1c] 20 crash cycles: free frames {base_free} -> {end_free} (delta {cycle20_frame_delta})");
        Ok(SfiReport { unsafe_rejected, fs_cap_eacces_ok: true, fuel_consumed, guard_pf_caught, sfi_arena_reclaimed_frames, cycle20_frame_delta })
    })();
    if result.is_err() {
        // Whatever stopped the suite, the probe module does not stay loaded (a second unload
        // of a handle is refused by its generation and does nothing).
        modules::__relax_module_unload(handle);
    }
    result
}

// ---------------------------------------------------------------------------------------------
// Slice 2A..4B: x86-64 network, window manager, GPU compositor, and multi-VAS helpers
// ---------------------------------------------------------------------------------------------
#[cfg(target_arch = "x86_64")]
mod x86_domains {
use super::*;

/// The network stack's domain: `main` and the stack's sources beside it.
pub const NET_ROOT: &str = "/apps/makepad_net/src/main.rs";
/// The file a live patch of the network stack edits.
pub const NET_TCP_PATH: &str = "/apps/makepad_net/src/tcp.rs";
/// The test program: std's sockets over the network domain, and a crash for the leak check.
pub const S2A_TEST_ROOT: &str = "/apps/s2a_test/src/main.rs";

/// One unit with the network stack and the test program.
pub struct NetRuntime {
    pub unit: Box<Unit>,
    pub krate_net: u32,
    pub krate_test: u32,
}

impl NetRuntime {
    pub fn unit_ptr(&mut self) -> *mut Unit {
        &mut *self.unit as *mut Unit
    }

    pub fn entry_of(&mut self, krate: u32, name: &str) -> Result<u64, String> {
        entry_in(&mut self.unit, krate, name)
    }
}

/// Loads Relax's std, the network stack (`makepad_net`) and the test program (`s2a_test`, which
/// uses the stack's TLS) into one `Program`, and makes the `Unit` they are compiled in.
pub fn build_net_unit(session: &Arc<relax_compiler::Session>) -> Result<NetRuntime, String> {
    prepare_compiler();
    let cfg = relax_compiler::cfg::CfgSet::host(session, &[]);
    let mut prog = Program::new(session);
    let (core, base_deps) = relax_compiler::load_std_crates(session, &mut prog)?;
    let krate_net = prog.load_crate_deferred("makepad_net", NET_ROOT, 2021, cfg.clone(), base_deps.clone())?;
    let mut test_deps = base_deps;
    test_deps.push((prog.syms.intern("makepad_net"), krate_net));
    let krate_test = prog.load_crate_deferred("s2a_test", S2A_TEST_ROOT, 2021, cfg, test_deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() {
        return Err(format!("the programs do not load:\n{}", prog.errors.join("\n")));
    }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut unit = Unit::new(prog, tcx, core);
    unsafe { jit::set_runtime_unit(&mut *unit as *mut Unit) };
    if jit::FAULTS_FATAL.load(Ordering::Relaxed) {
        return Err("faults in compiled code are set to end the image, so a domain's crash cannot be contained".to_string());
    }
    Ok(NetRuntime { unit, krate_net, krate_test })
}

// ---------------------------------------------------------------------------------------------
// Slice 2B: the window manager and its apps
// ---------------------------------------------------------------------------------------------

/// The window manager's domain: `main` and the compositor's sources beside it.
pub const WM_ROOT: &str = "/apps/makepad_wm/src/main.rs";
/// A window whose colour a live patch changes.
pub const DEMO_LIVE_ROOT: &str = "/apps/demo_live/src/main.rs";
/// A canvas that shows the input it gets.
pub const DEMO_INPUT_ROOT: &str = "/apps/demo_input/src/main.rs";
/// A window whose program crashes.
pub const DEMO_CRASH_ROOT: &str = "/apps/demo_crash/src/main.rs";
const DEMO_CRASH_FOLDER: &str = "/apps/demo_crash";
/// Sub-Slice 2C's remote desktop server: with it in the store, the image boots that slice.
pub const DESKLINK_ROOT: &str = "/apps/desklink_srv/src/main.rs";

/// One unit with the host API, the window manager and the three apps.
pub struct WmRuntime {
    pub unit: Box<Unit>,
    pub krate_host_api: u32,
    pub krate_wm: u32,
    pub krate_live: u32,
    pub krate_input: u32,
    pub krate_crash: u32,
}

impl WmRuntime {
    pub fn unit_ptr(&mut self) -> *mut Unit {
        &mut *self.unit as *mut Unit
    }

    pub fn entry_of(&mut self, krate: u32, name: &str) -> Result<u64, String> {
        entry_in(&mut self.unit, krate, name)
    }
}

/// Loads Relax's std, the host API crate (with the window manager's `surface`, `input` and
/// `font8x16` beside it), the window manager (`makepad_wm`) and the apps (`demo_live`,
/// `demo_input`, `demo_crash`) into one `Program`, and makes the `Unit` they are compiled in.
pub fn build_wm_unit(session: &Arc<relax_compiler::Session>) -> Result<WmRuntime, String> {
    prepare_compiler();
    let cfg = relax_compiler::cfg::CfgSet::host(session, &[]);
    let mut prog = Program::new(session);
    let (core, base_deps) = relax_compiler::load_std_crates(session, &mut prog)?;
    let krate_host_api = prog.load_crate_deferred("makepados_host_api", HOST_API_ROOT, 2021, cfg.clone(), base_deps.clone())?;
    let mut app_deps = base_deps;
    app_deps.push((prog.syms.intern("makepados_host_api"), krate_host_api));
    let krate_wm = prog.load_crate_deferred("makepad_wm", WM_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_live = prog.load_crate_deferred("demo_live", DEMO_LIVE_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_input = prog.load_crate_deferred("demo_input", DEMO_INPUT_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_crash = prog.load_crate_deferred("demo_crash", DEMO_CRASH_ROOT, 2021, cfg, app_deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() {
        return Err(format!("the programs do not load:\n{}", prog.errors.join("\n")));
    }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut unit = Unit::new(prog, tcx, core);
    unsafe { jit::set_runtime_unit(&mut *unit as *mut Unit) };
    if jit::FAULTS_FATAL.load(Ordering::Relaxed) {
        return Err("faults in compiled code are set to end the image, so a domain's crash cannot be contained".to_string());
    }
    Ok(WmRuntime { unit, krate_host_api, krate_wm, krate_live, krate_input, krate_crash })
}

/// The desktop, its socket provider and its remote viewer endpoint share the same compiler.
pub struct DesklinkRuntime {
    pub unit: Box<Unit>,
    pub net: u32,
    pub wm: u32,
    pub live: u32,
    pub input: u32,
    pub desklink: u32,
}

impl DesklinkRuntime {
    pub fn spawn(&mut self, krate: u32, name: &'static str, folder: &'static str) -> Result<(u64, JoinHandle<Result<(), String>>), String> {
        let entry = entry_in(&mut self.unit, krate, "main")?;
        let base = domain::create(&self.unit);
        if base == 0 { return Err(format!("no static block for {name}")); }
        match spawn_domain(name, folder, &mut *self.unit, base, entry) {
            Ok(thread) => Ok((base, thread)),
            Err(e) => { domain::destroy(base); Err(e) }
        }
    }
}

pub fn build_desklink_unit(session: &Arc<relax_compiler::Session>) -> Result<DesklinkRuntime, String> {
    prepare_compiler();
    let cfg = relax_compiler::cfg::CfgSet::host(session, &[]);
    let mut prog = Program::new(session);
    let (core, base_deps) = relax_compiler::load_std_crates(session, &mut prog)?;
    let net = prog.load_crate_deferred("makepad_net", NET_ROOT, 2021, cfg.clone(), base_deps.clone())?;
    let host = prog.load_crate_deferred("makepados_host_api", HOST_API_ROOT, 2021, cfg.clone(), base_deps.clone())?;
    let mut app_deps = base_deps;
    app_deps.push((prog.syms.intern("makepados_host_api"), host));
    let wm = prog.load_crate_deferred("makepad_wm", WM_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let live = prog.load_crate_deferred("demo_live", DEMO_LIVE_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let input = prog.load_crate_deferred("demo_input", DEMO_INPUT_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    app_deps.push((prog.syms.intern("makepad_os_net"), net));
    let desklink = prog.load_crate_deferred("desklink_srv", DESKLINK_ROOT, 2021, cfg, app_deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() { return Err(prog.errors.join("\n")); }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut unit = Unit::new(prog, tcx, core);
    unsafe { jit::set_runtime_unit(&mut *unit) };
    if jit::FAULTS_FATAL.load(Ordering::Relaxed) { return Err("the JIT cannot contain domain faults".into()); }
    Ok(DesklinkRuntime { unit, net, wm, live, input, desklink })
}

/// One life of `demo_crash` as a crash: a fresh domain entered on a small thread held to its
/// folder; its `main` opens a surface, waits to be tiled, commits a frame and runs its stack
/// into the guard page. The thread joined, its surfaces are destroyed (the window manager tiles
/// again) and the domain's statics freed. Returns the crash (`kind`, message, fault address) and
/// how many surfaces the domain had open, and where its statics were with the free frames at
/// each stage (for a leak's account).
pub(crate) fn wm_crash_cycle(up: *mut Unit, entry: u64, ordinal: usize) -> Result<(String, String, u64, usize, String), String> {
    let free = || ipc::pal().map_or(0, |pal| (pal.free_frames)());
    let at_start = free();
    let base = domain::create(unsafe { &*up });
    let created = free();
    let ptr = UnitPtr(up);
    let ran = on_thread(&format!("domain-crash-demo_crash-{ordinal}"), CRASH_STACK, Some(DEMO_CRASH_FOLDER), move || {
        let ptr = ptr;
        unsafe { jit::call_jit_in(ptr.0, base, entry, 0) }.map(|_| ()).map_err(|panic| (panic.kind, panic.message, panic.fault_addr))
    });
    let joined = free();
    // The thread is gone whatever it did: its surfaces and statics can go.
    #[cfg(target_arch = "x86_64")]
    let destroyed = crate::wm_bridge::destroy_domain_surfaces(base);
    #[cfg(not(target_arch = "x86_64"))]
    let destroyed = 0usize;
    let surfaces_gone = free();
    domain::destroy(base);
    let account = format!("statics at {base:#x}: free {at_start} -> {created} made -> {joined} joined -> {surfaces_gone} surfaces gone -> {} destroyed", free());
    match ran? {
        Ok(()) => Err(format!("crash cycle {ordinal}: demo_crash returned instead of crashing (it was never tiled?)")),
        Err((kind, message, fault_addr)) => Ok((kind, message, fault_addr, destroyed, account)),
    }
}

// ---------------------------------------------------------------------------------------------
// Slice 4A: the window manager composing on the GPU, and two GPU apps
// ---------------------------------------------------------------------------------------------

/// A window the GPU draws (`fb_gradient` into a VRAM buffer it shows with `commit_gpu`).
pub const DEMO_GPU_ROOT: &str = "/apps/demo_gpu/src/main.rs";
pub const DEMO_GPU_FOLDER: &str = "/apps/demo_gpu";
/// A GPU window whose program probes the GPU's domain boundary and crashes.
pub const DEMO_GPU_CRASH_ROOT: &str = "/apps/demo_gpu_crash/src/main.rs";
const DEMO_GPU_CRASH_FOLDER: &str = "/apps/demo_gpu_crash";

/// One unit with the host API, the window manager and the four apps of the GPU desktop.
pub struct GpuWmRuntime {
    pub unit: Box<Unit>,
    pub krate_host_api: u32,
    pub krate_wm: u32,
    pub krate_live: u32,
    pub krate_input: u32,
    pub krate_gpu: u32,
    pub krate_gpu_crash: u32,
}

impl GpuWmRuntime {
    pub fn unit_ptr(&mut self) -> *mut Unit {
        &mut *self.unit as *mut Unit
    }

    pub fn entry_of(&mut self, krate: u32, name: &str) -> Result<u64, String> {
        entry_in(&mut self.unit, krate, name)
    }
}

/// Loads Relax's std, the host API crate, the window manager and the apps (`demo_live`,
/// `demo_input`, `demo_gpu`, `demo_gpu_crash`) into one `Program`, and makes their `Unit`.
pub fn build_gpu_wm_unit(session: &Arc<relax_compiler::Session>) -> Result<GpuWmRuntime, String> {
    prepare_compiler();
    let cfg = relax_compiler::cfg::CfgSet::host(session, &[]);
    let mut prog = Program::new(session);
    let (core, base_deps) = relax_compiler::load_std_crates(session, &mut prog)?;
    let krate_host_api = prog.load_crate_deferred("makepados_host_api", HOST_API_ROOT, 2021, cfg.clone(), base_deps.clone())?;
    let mut app_deps = base_deps;
    app_deps.push((prog.syms.intern("makepados_host_api"), krate_host_api));
    let krate_wm = prog.load_crate_deferred("makepad_wm", WM_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_live = prog.load_crate_deferred("demo_live", DEMO_LIVE_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_input = prog.load_crate_deferred("demo_input", DEMO_INPUT_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_gpu = prog.load_crate_deferred("demo_gpu", DEMO_GPU_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_gpu_crash = prog.load_crate_deferred("demo_gpu_crash", DEMO_GPU_CRASH_ROOT, 2021, cfg, app_deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() {
        return Err(format!("the programs do not load:\n{}", prog.errors.join("\n")));
    }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut unit = Unit::new(prog, tcx, core);
    unsafe { jit::set_runtime_unit(&mut *unit as *mut Unit) };
    if jit::FAULTS_FATAL.load(Ordering::Relaxed) {
        return Err("faults in compiled code are set to end the image, so a domain's crash cannot be contained".to_string());
    }
    Ok(GpuWmRuntime { unit, krate_host_api, krate_wm, krate_live, krate_input, krate_gpu, krate_gpu_crash })
}

/// What one life of `demo_gpu_crash` left: the crash (`kind`, message, fault address), the
/// surfaces destroyed, the VRAM buffers and kernels reclaimed, and the free frames' account.
pub(crate) struct GpuCrash {
    pub kind: String,
    pub message: String,
    pub fault: u64,
    pub surfaces: usize,
    pub buffers: usize,
    pub kernels: usize,
    pub account: String,
}

/// One life of `demo_gpu_crash` as a crash, as `wm_crash_cycle` runs `demo_crash`: once its
/// thread is joined, its surfaces are destroyed, then everything it held on the GPU is
/// reclaimed (a graph of the compositor's that read its buffer is freed first), then its
/// statics.
pub(crate) fn gpu_wm_crash_cycle(up: *mut Unit, entry: u64, ordinal: usize) -> Result<GpuCrash, String> {
    let free = || ipc::pal().map_or(0, |pal| (pal.free_frames)());
    let at_start = free();
    let base = domain::create(unsafe { &*up });
    let ptr = UnitPtr(up);
    let ran = on_thread(&format!("domain-crash-demo_gpu_crash-{ordinal}"), CRASH_STACK, Some(DEMO_GPU_CRASH_FOLDER), move || {
        let ptr = ptr;
        unsafe { jit::call_jit_in(ptr.0, base, entry, 0) }.map(|_| ()).map_err(|panic| (panic.kind, panic.message, panic.fault_addr))
    });
    let joined = free();
    #[cfg(target_arch = "x86_64")]
    let (surfaces, buffers, kernels) = {
        let s = crate::wm_bridge::destroy_domain_surfaces(base);
        let (b, k) = crate::nv_bridge::reclaim_domain_gpu(base);
        (s, b, k)
    };
    #[cfg(not(target_arch = "x86_64"))]
    let (surfaces, buffers, kernels) = (0usize, 0usize, 0usize);
    let reclaimed = free();
    domain::destroy(base);
    let account = format!("statics at {base:#x}: free {at_start} -> {joined} joined -> {reclaimed} surfaces and GPU reclaimed -> {} destroyed", free());
    match ran? {
        Ok(()) => Err(format!("crash cycle {ordinal}: demo_gpu_crash returned instead of crashing (it was never tiled, or its kernel did not run?)")),
        Err((kind, message, fault)) => Ok(GpuCrash { kind, message, fault, surfaces, buffers, kernels, account }),
    }
}

// ---------------------------------------------------------------------------------------------
// Slice 4B: a channel and a GPU address space per domain; a second GPU app, a hostile one
// ---------------------------------------------------------------------------------------------

/// A second GPU window: a rounded card (`wm_sdf_card`) drawn on a channel of its own, whose
/// accent turns amber at a click.
pub const DEMO_GPU_UI_ROOT: &str = "/apps/demo_gpu_ui/src/main.rs";
pub const DEMO_GPU_UI_FOLDER: &str = "/apps/demo_gpu_ui";
/// A GPU program that points `hostile_poke` at VRAM that is not its own (the address in its
/// folder's `target.txt`).
pub const DEMO_GPU_HOSTILE_ROOT: &str = "/apps/demo_gpu_hostile/src/main.rs";
pub const DEMO_GPU_HOSTILE_FOLDER: &str = "/apps/demo_gpu_hostile";
/// The stack of `demo_gpu_hostile`'s thread.
const HOSTILE_GPU_STACK: usize = 1 << 20;

/// One unit with the host API, the window manager and the apps of the Slice 4B desktop.
pub struct GpuIsoRuntime {
    pub unit: Box<Unit>,
    pub krate_host_api: u32,
    pub krate_wm: u32,
    pub krate_live: u32,
    pub krate_gpu: u32,
    pub krate_gpu_ui: u32,
    pub krate_hostile: u32,
}

impl GpuIsoRuntime {
    pub fn unit_ptr(&mut self) -> *mut Unit {
        &mut *self.unit as *mut Unit
    }

    pub fn entry_of(&mut self, krate: u32, name: &str) -> Result<u64, String> {
        entry_in(&mut self.unit, krate, name)
    }
}

/// Loads Relax's std, the host API crate, the window manager and the apps (`demo_live`,
/// `demo_gpu`, `demo_gpu_ui`, `demo_gpu_hostile`) into one `Program`, and makes their `Unit`.
pub fn build_s4b_unit(session: &Arc<relax_compiler::Session>) -> Result<GpuIsoRuntime, String> {
    prepare_compiler();
    let cfg = relax_compiler::cfg::CfgSet::host(session, &[]);
    let mut prog = Program::new(session);
    let (core, base_deps) = relax_compiler::load_std_crates(session, &mut prog)?;
    let krate_host_api = prog.load_crate_deferred("makepados_host_api", HOST_API_ROOT, 2021, cfg.clone(), base_deps.clone())?;
    let mut app_deps = base_deps;
    app_deps.push((prog.syms.intern("makepados_host_api"), krate_host_api));
    let krate_wm = prog.load_crate_deferred("makepad_wm", WM_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_live = prog.load_crate_deferred("demo_live", DEMO_LIVE_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_gpu = prog.load_crate_deferred("demo_gpu", DEMO_GPU_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_gpu_ui = prog.load_crate_deferred("demo_gpu_ui", DEMO_GPU_UI_ROOT, 2021, cfg.clone(), app_deps.clone())?;
    let krate_hostile = prog.load_crate_deferred("demo_gpu_hostile", DEMO_GPU_HOSTILE_ROOT, 2021, cfg, app_deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() {
        return Err(format!("the programs do not load:\n{}", prog.errors.join("\n")));
    }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut unit = Unit::new(prog, tcx, core);
    unsafe { jit::set_runtime_unit(&mut *unit as *mut Unit) };
    if jit::FAULTS_FATAL.load(Ordering::Relaxed) {
        return Err("faults in compiled code are set to end the image, so a domain's crash cannot be contained".to_string());
    }
    Ok(GpuIsoRuntime { unit, krate_host_api, krate_wm, krate_live, krate_gpu, krate_gpu_ui, krate_hostile })
}

/// What one life of `demo_gpu_hostile` left: the VRAM buffers and kernels reclaimed after it
/// returned, and the free frames' account.
pub(crate) struct GpuHostile {
    pub buffers: usize,
    pub kernels: usize,
    pub account: String,
}

/// One life of `demo_gpu_hostile`: a fresh domain on a thread of its own held to its folder,
/// which pokes the address in `target.txt` from its own channel and returns; joined, then
/// everything it held on the GPU reclaimed (its channel, stopped on the fault, with it), then
/// its statics.
pub(crate) fn gpu_hostile_cycle(up: *mut Unit, entry: u64, ordinal: usize) -> Result<GpuHostile, String> {
    let free = || ipc::pal().map_or(0, |pal| (pal.free_frames)());
    let at_start = free();
    let base = domain::create(unsafe { &*up });
    let ptr = UnitPtr(up);
    let ran = on_thread(&format!("domain-demo_gpu_hostile-{ordinal}"), HOSTILE_GPU_STACK, Some(DEMO_GPU_HOSTILE_FOLDER), move || {
        let ptr = ptr;
        unsafe { jit::call_jit_in(ptr.0, base, entry, 0) }.map(|_| ()).map_err(|panic| format!("{} ({}) at {:#x}", panic.message, panic.kind, panic.fault_addr))
    });
    let joined = free();
    let (buffers, kernels) = crate::nv_bridge::reclaim_domain_gpu(base);
    let reclaimed = free();
    domain::destroy(base);
    let account = format!("statics at {base:#x}: free {at_start} -> {joined} joined -> {reclaimed} GPU reclaimed -> {} destroyed", free());
    match ran? {
        Ok(()) => Ok(GpuHostile { buffers, kernels, account }),
        Err(why) => Err(format!("hostile cycle {ordinal}: demo_gpu_hostile crashed: {why}")),
    }
}
}

#[cfg(target_arch = "x86_64")]
pub use x86_domains::*;
