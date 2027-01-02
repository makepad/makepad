//! Relax's entry into the machine-code back end (relax-backend): installs Relax's compile
//! profilers as the back end's probe, and on AArch64 sends the functions selected for the
//! threaded interpreter (RELAX_INTERP / RELAX_NO_CODEGEN) there instead.

use relax_backend::rir::{Func, Reloc, RelocAt, RelocKind};
#[cfg(target_arch = "aarch64")]
use relax_backend::arm64 as target;
#[cfg(not(target_arch = "aarch64"))]
use relax_backend::x64 as target;
use std::cell::RefCell;

struct RelaxProbe;

/// Pushes onto a thread's probe stack; the stack grows in the kept heap: it outlives the build
/// whose job arena it would otherwise be grown in (a job survivor for the thread's life).
fn push_kept<T>(v: &mut Vec<T>, x: T) {
    if v.len() == v.capacity() {
        let _k = relax_session::phase::kept();
        v.reserve(8);
    }
    v.push(x);
}

thread_local! {
    static PHASES: RefCell<Vec<crate::fncost::Phase>> = const { RefCell::new(Vec::new()) };
    static SCOPES: RefCell<Vec<crate::warm::Scope>> = const { RefCell::new(Vec::new()) };
}

impl relax_backend::probe::Probe for RelaxProbe {
    fn cost_enabled(&self) -> bool {
        crate::fncost::enabled()
    }
    // A function compiled while its thread's locals are being destroyed (a lazily compiled TLS
    // destructor) finds the stacks gone: its guards are then not kept (profiling only).
    fn phase_enter(&self, phase: usize) {
        // Both native targets enter codegen, register allocation and emission here.
        // Check before pushing: an unwind here has no phase guard to pop the stack.
        relax_base::zone_alloc::pass_checkpoint();
        let mut p = Some(crate::fncost::phase(phase));
        let _ = PHASES.try_with(|s| push_kept(&mut s.borrow_mut(), p.take().unwrap()));
        std::mem::forget(p);
    }
    fn phase_leave(&self) {
        let p = PHASES.try_with(|s| s.borrow_mut().pop()).ok().flatten();
        drop(p);
    }
    fn backend_enter(&self, name: &str) {
        let mut s = Some(crate::warm::Scope::backend(name));
        let _ = SCOPES.try_with(|v| push_kept(&mut v.borrow_mut(), s.take().unwrap()));
        std::mem::forget(s);
    }
    fn backend_leave(&self) {
        let s = SCOPES.try_with(|v| v.borrow_mut().pop()).ok().flatten();
        drop(s);
    }
    fn size(&self, f: &Func) {
        crate::fncost::size(false, f);
    }
    fn code(&self, bytes: usize) {
        crate::fncost::code(bytes);
    }
}

/// Installs Relax's profilers as the back end's probe (idempotent; one load once installed).
#[inline]
pub fn install_probe() {
    static P: RelaxProbe = RelaxProbe;
    relax_backend::probe::install(&P);
}

pub fn compile(options: &relax_session::Options, f: &Func, env: &target::Env) -> Result<target::Compiled, String> {
    compile_freq(options, f, env, None)
}

/// RELAX_OUTLINE_WHOLE: comma-separated function name suffixes whose entire native body runs
/// as a private part. Exercises the joined install, unwind and inspection paths.
#[inline]
pub fn outline_whole(name: &str) -> bool {
    static SUFFIXES: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    relax_session::phase::env_once(&SUFFIXES, "RELAX_OUTLINE_WHOLE").is_some_and(|s| s.split(',').any(|p| !p.is_empty() && name.ends_with(p)))
}

/// `compile` with measured block frequencies of `f` (0..=1 of its hottest block, per block), which
/// the register allocator weighs uses by instead of loop depth.
pub fn compile_freq(options: &relax_session::Options, f: &Func, env: &target::Env, freq: Option<&[f32]>) -> Result<target::Compiled, String> {
    if outline_whole(f.name()) {
        match compile_whole(options, f, env, freq) {
            Ok(mut joined) => {
                joined.relocs.extend(f.aux().notes.iter().map(|&s| RelocAt { at: 0, kind: RelocKind::Note, target: Reloc::Sym(s) }));
                return Ok(joined);
            }
            Err(why) => eprintln!("RELAX_OUTLINE_WHOLE: {}: {}", f.name(), why),
        }
    }
    let mut c = compile_freq_inner(options, f, env, freq)?;
    c.relocs.extend(f.aux().notes.iter().map(|&s| RelocAt { at: 0, kind: RelocKind::Note, target: Reloc::Sym(s) }));
    // the inline stack goes with the code, in its pc map (rir::inline_pc_entries)
    if !f.aux().inl.is_empty() && !c.pc_map.is_empty() {
        c.pc_map.extend(relax_backend::rir::inline_pc_entries(f));
    }
    Ok(c)
}

fn compile_whole(options: &relax_session::Options, f: &Func, env: &target::Env, freq: Option<&[f32]>) -> Result<target::Compiled, String> {
    use relax_backend::rir::Callee;
    if f.aux().cabi.is_some() { return Err("C ABI".into()); }
    if f.naked() { return Err("naked function".into()); }
    if f.sret().is_some() { return Err("indirect result".into()); }
    if crate::web32::applies(env.syms).is_some() { return Err("web32".into()); }
    let mut part = compile_freq_inner(options, f, env, freq)?;
    if crate::interp::blob::is_blob(&part.code) { return Err("interpreter body".into()); }
    if !f.aux().inl.is_empty() && !part.pc_map.is_empty() {
        part.pc_map.extend(relax_backend::rir::inline_pc_entries(f));
    }
    let mut h = Func::new(f.name().to_string(), f.file);
    let params: Vec<_> = f.params.iter().map(|v| h.vreg(f.cls(v.vreg))).collect();
    h.set_params(&params);
    h.set_rets(f.rets());
    let results: Vec<_> = f.rets().iter().map(|&c| h.vreg(c)).collect();
    let pos = f.blocks.pos(0).first().unwrap_or(f.blocks.term_pos(0));
    h.block();
    let call = h.ops.call(Callee::Part(None), params, results.clone());
    h.blocks.at_mut(0).push(call, pos);
    h.blocks[0].term = h.ops.ret(results);
    h.blocks.set_term_pos(0, pos);
    target::join_part(target::compile_freq(options, &h, env, None)?, part)
}

fn compile_freq_inner(options: &relax_session::Options, f: &Func, env: &target::Env, freq: Option<&[f32]>) -> Result<target::Compiled, String> {
    install_probe();
    // Keep the actual backend input alongside RELAX_DUMP's source RIR,
    // including baseline/O1 bodies transformed for W32 execution.
    static DUMP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *DUMP.get_or_init(|| std::env::var_os("RELAX_DUMP").is_some()) {
        target::set_rir_map(true);
    }
    // the wasm32 web target's program (web32.rs): pointers are offsets into its window
    if let Some(c) = crate::web32::applies(env.syms) {
        let mut g = f.clone();
        crate::web32::transform(&mut g, &c, env.sym_class)?;
        g.verify_after("web32::transform")?;
        return compile_native(options, &g, env, freq);
    }
    compile_native(options, f, env, freq)
}

fn compile_native(options: &relax_session::Options, f: &Func, env: &target::Env, freq: Option<&[f32]>) -> Result<target::Compiled, String> {
    #[cfg(target_arch = "aarch64")]
    {
        // the function runs in the threaded interpreter (interp.rs, RELAX_INTERP /
        // RELAX_NO_CODEGEN): its "code" is the interpreter's relocatable form (interp/blob.rs)
        if let Some((code, relocs)) = crate::interp::maybe_compile(options, f, env.slots, env.syms, env.sym_class, env.tls_slow, env.resume) {
            let n = code.len() as u32;
            return Ok(target::Compiled { used_features: f.used_features, code, pc_map: Vec::new(), frame_size: 0, text_len: n, alloc_sig: 0, relocs, part_calls: Vec::new(), rir_map: Vec::new(), rir_emitted: String::new() });
        }
        // research (ios-interp): RELAX_INTERP_STATS=1 also sums the machine-code backend's
        // time and output for functions compiled natively, to compare with the interpreter's lowering
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *ON.get_or_init(|| std::env::var_os("RELAX_INTERP_STATS").is_some()) {
            let t = std::time::Instant::now();
            let r = target::compile_freq(options, f, env, freq);
            if let Ok(c) = &r {
                crate::interp::note_native(t.elapsed().as_nanos() as u64, c.code.len() as u64, f.blocks.iter().map(|b| b.insts.len() as u64 + 1).sum());
            }
            return r;
        }
    }
    target::compile_freq(options, f, env, freq)
}
