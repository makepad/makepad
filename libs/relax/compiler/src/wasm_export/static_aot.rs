//! Closed-world Wasm compilation. Roots come from the source and the host
//! contract. Only the optimized bodies and their initial data add more edges.
#![forbid(unsafe_code)]

pub use super::cargo_aot::{compile_workspace, compile_workspace_to_file};
use super::{address_taken, direct_calls, place_symbols, prepare_body, validate, Unit};
use crate::aot_kernel::{self, KernelAuditReport};
use crate::jit::FnKey;
use crate::options::{CheckTarget, PtrWidth};
use crate::program::{DefId, DefKind, Program};
use relax_backend::{asm, passes, rir::{Func, Inst, Sym}, wasm};
pub use relax_codegen::OptObjective;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct RootSpec {
    /// Export the crate's fn main() with this name. None for a library.
    pub main: Option<String>,
    /// Include all explicitly named C exports of the root crate.
    pub exports: bool,
    /// Required C export names, even when automatic discovery is off.
    pub symbols: Vec<String>,
    /// Additional named C exports selected by prefix.
    pub export_prefixes: Vec<String>,
    /// Include exports defined by dependencies.
    pub all_crates: bool,
}

impl Default for RootSpec {
    fn default() -> Self {
        Self { main: Some("t0".into()), exports: true, symbols: Vec::new(), export_prefixes: Vec::new(), all_crates: false }
    }
}

#[derive(Clone, Debug)]
pub struct StaticWasmOptions {
    pub roots: RootSpec,
    /// Restrict actual imports (including backend helpers) to env.js_*.
    pub web: bool,
    pub memory64: bool,
    pub export_table: bool,
    pub growable_table: bool,
    pub opt_objective: OptObjective,
    pub module_inline: bool,
    pub merge_similar: bool,
    pub custom_sections: bool,
    pub no_location_detail: bool,
    /// Only blank unused statements with an explicit use record.
    pub splash_record: Option<std::path::PathBuf>,
    /// Optional per-build store for relocatable function bodies.
    pub cache_path: Option<std::path::PathBuf>,
    /// Emitter settings. The target above determines memory64. Untraced
    /// imports are always disabled. External table ABIs are derived from
    /// CSig at CIndirect sites and C entries, including six-i32 kernels.
    pub wasm: wasm::Options,
}

impl Default for StaticWasmOptions {
    fn default() -> Self {
        Self {
            roots: RootSpec::default(), web: true, memory64: false,
            export_table: true, growable_table: true,
            opt_objective: OptObjective::SizeCompressed,
            // The extra call-site constants cost more at q11 than the shared bodies save.
            module_inline: true, merge_similar: false, custom_sections: true, splash_record: None,
            no_location_detail: false, cache_path: None,
            wasm: wasm::Options { panic_abort: true, heap_pages: 0, untraced_import: false, ..Default::default() },
        }
    }
}

impl StaticWasmOptions {
    fn optimize_loops(&self) -> bool {
        self.opt_objective == OptObjective::SizeCompressed && self.module_inline && !self.memory64 && self.wasm.panic_abort
    }
}

pub(super) fn configure(session: &mut crate::Session, opts: &StaticWasmOptions) -> Result<(), String> {
    if !crate::web::RUNTIME { return Err("unsupported Wasm compiler host".into()); }
    if crate::web32::on() { return Err("start a fresh compiler process after compiling wasm32".into()); }
    let options = &mut session.options;
    options.check_target = CheckTarget::Web(if opts.memory64 { PtrWidth::W64 } else { PtrWidth::W32 });
    options.target = options.check_target.triple().into();
    options.unwind = !opts.wasm.panic_abort;
    options.web_threads = if opts.wasm.shared_max_pages.is_some() { crate::options::WebThreads::On } else { crate::options::WebThreads::Off };
    options.no_asm = true;
    options.live = false;
    options.ctfe = crate::options::Ctfe::On;
    options.tyck_ahead = false;
    options.opt.push("-licmconst".into());
    Ok(())
}

// These bindings are part of the target, independent of which packages
// use them. Load them in the core module so ordinary imports, signatures,
// and monomorphization apply, including for a function used as a callback.
fn simd_bindings(prog: &mut Program, core: u32) -> Result<(), String> {
    let mut module = prog.crates[core as usize].root_mod;
    for name in ["arch", "wasm32"] {
        let Some(d) = prog.syms.get(name).and_then(|sym| prog.lookup_in_container(prog.mods[module as usize].def, sym, true))
            else { return Err(format!("missing core architecture module {name}")) };
        module = prog.def(d).sub;
    }
    let file = crate::parser::parse_owned(&prog.session, include_bytes!("simd128.rs").to_vec(), 2021)
        .map_err(|(at, msg)| format!("Wasm SIMD bindings at {at}: {msg}"))?;
    prog.add_generated_file("core/arch/wasm32/simd128.rs", file, core, module)?;
    Ok(())
}

pub(super) fn extend_core(unit: &mut Unit) -> Result<(), String> {
    let first = unit.prog.defs.len();
    simd_bindings(&mut unit.prog, unit.core_crate)?;
    let defs: Vec<_> = (first..unit.prog.defs.len()).map(|n| DefId(n as u32)).collect();
    let errors = unit.tcx.collect_added(&unit.prog, &defs, false);
    if !errors.is_empty() { return Err(errors.join("\n")); }
    Ok(())
}

/// Compile an edition-2021 source root and local libraries in dependency order.
/// Like other users of Unit, use a fresh compiler process for a wasm32 program
/// (the target has one fixed address window per process).
pub fn compile(path: &str, dependencies: &[(&str, &str)], opts: &StaticWasmOptions) -> Result<wasm::Output, String> {
    let mut session = crate::Session::default();
    configure(&mut session, opts)?;
    let session = Arc::new(session);
    let mut prog = Program::new(&session);
    prog.std_simd = crate::std_simd_wanted(dependencies.iter().map(|d| d.1).chain([path]));
    let (core, mut deps) = crate::load_std_crates(&session, &mut prog)?;
    simd_bindings(&mut prog, core)?;
    let cfg = crate::program_cfg(&session, &[]);
    for &(name, source) in dependencies {
        let id = prog.load_crate_deferred(name, source, 2021, cfg.clone(), deps.clone())?;
        deps.push((prog.syms.intern(name), id));
    }
    let root = prog.load_crate_deferred("program", path, 2021, cfg, deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() { return Err(prog.errors.join("\n")); }
    if !prog.global_asms.is_empty() { return Err("global assembly has no wasm form".into()); }
    // Source discovery uses the original paths. Caller locations in the
    // output must be independent of the build directory.
    for (file, &krate) in prog.file_paths.iter_mut().zip(&prog.file_crate) {
        let info = &prog.crates[krate as usize];
        let Some(dir) = Path::new(info.root_path()).parent() else { continue };
        if let Ok(relative) = Path::new(file).strip_prefix(dir) {
            *file = format!("{}/{}", prog.syms.str(info.name), relative.display());
        }
    }
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    if !tcx.errors.is_empty() { return Err(tcx.errors.join("\n")); }
    let roots = roots(&prog, &tcx, root, &opts.roots)?;
    let mut unit = Unit::new(prog, tcx, core);
    // the program's `#[global_allocator]` is the one the root links
    unit.aot_root_crate = Some(root);
    if opts.memory64 {
        return aot_kernel::with_aot_unit(unit, |u| link(u, roots, opts));
    }
    // The wasm32 window is process-owned. Use normal program-unit drop:
    // auxiliary retirement assumes a native-sized data reservation, which
    // would extend into the window's slots and thread-local blocks.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::owner::call(crate::owner::Class::Program, || link(&mut unit, roots, opts))
    })).map_err(|_| "wasm32 compiler query unwound".to_string())?
}

/// Open the destination only after all compile, link and host checks pass.
pub fn compile_to_file(path: &str, dependencies: &[(&str, &str)], opts: &StaticWasmOptions, dest: &Path) -> Result<wasm::Stats, String> {
    write_output(compile(path, dependencies, opts)?, dest)
}

pub(super) fn write_output(output: wasm::Output, dest: &Path) -> Result<wasm::Stats, String> {
    std::fs::write(dest, output.bytes).map_err(|e| format!("{}: {e}", dest.display()))?;
    Ok(output.stats)
}

pub(super) fn roots(prog: &Program, tcx: &crate::tcx::Tcx, root: u32, spec: &RootSpec) -> Result<BTreeMap<String, DefId>, String> {
    let mut roots = BTreeMap::new();
    let mut add = |name: String, d: DefId| -> Result<(), String> {
        if !tcx.fn_sig(prog, d).is_some_and(|s| s.header.abi == crate::types::Abi::C) {
            return Ok(());
        }
        if tcx.fn_generic_count(prog, d).unwrap_or(0) != 0 { return Err(format!("generic Wasm export {name}")); }
        if roots.insert(name.clone(), d).is_some() { return Err(format!("duplicate Wasm export {name}")); }
        Ok(())
    };
    if spec.all_crates && !spec.export_prefixes.is_empty() {
        for (name, d) in crate::run::exported_fns(prog, &spec.export_prefixes)? {
            add(name, d)?;
        }
    }
    // Root-only discovery must ignore duplicate symbols in unrelated dependencies.
    let by_prefix = |name: &str| spec.export_prefixes.iter().any(|p| name.starts_with(p));
    if spec.exports || (!spec.all_crates && !spec.export_prefixes.is_empty())
        || spec.symbols.iter().any(|name| !spec.all_crates || !by_prefix(name)) {
        for (i, def) in prog.defs.iter().enumerate() {
            if (!spec.all_crates && def.krate != root) || def.kind != DefKind::Fn { continue; }
            let d = DefId(i as u32);
            let f = &prog.files[def.file as usize];
            let mut symbol = None;
            for a in f.ast.list(f.ast.item(def.item).attrs) {
                let (mut lo, hi) = (a.toks.lo, a.toks.hi);
                if lo + 1 < hi && f.tok_text(lo) == "unsafe" && f.tok_text(lo + 1) == "(" { lo += 2; }
                if lo >= hi { continue; }
                match f.tok_text(lo) {
                    "no_mangle" => symbol = Some(prog.name(d).to_string()),
                    "export_name" if lo + 2 < hi && f.tok_text(lo + 1) == "=" =>
                        symbol = Some(crate::lit::unescape_str(f.tok_text(lo + 2))),
                    _ => {}
                }
            }
            let Some(name) = symbol else { continue };
            if by_prefix(&name) {
                if spec.all_crates { continue; }
            } else if !spec.exports && !spec.symbols.contains(&name) { continue; }
            add(name, d)?;
        }
    }
    for name in &spec.symbols {
        if !roots.contains_key(name) { return Err(format!("missing required C export {name}")); }
    }
    if let Some(name) = &spec.main {
        let d = crate::run::find_main(prog, root).ok_or("missing root fn main()")?;
        let sig = tcx.fn_sig(prog, d).ok_or("main has no signature")?;
        if sig.ret != tcx.tys.unit || !sig.params(&tcx.tys).is_empty() {
            return Err("expected fn main() returning ()".into());
        }
        if roots.insert(name.clone(), d).is_some() { return Err(format!("duplicate Wasm export {name}")); }
    }
    if roots.is_empty() { return Err("no static Wasm roots".into()); }
    for name in roots.keys() {
        if matches!(name.as_str(), "" | "memory" | "h" | "t" | "__stack_pointer" | "__indirect_function_table" | "__tls_base" | "__tls_size" | "__tls_align" | "__wasm_init_tls" | "__wasm_init_memory" | "__makepad_cannot_block") {
            return Err(format!("invalid or reserved Wasm export name {name:?}"));
        }
    }
    Ok(roots)
}

#[path = "packed.rs"]
mod packed;
#[path = "graph.rs"]
mod graph;
#[path = "loop_opt/mod.rs"]
mod loop_opt;
#[path = "incremental.rs"]
mod incremental;

/// Static constructors can copy uninitialized storage from the evaluation
/// stack. Use the same definition mask as constants before following pointers.
/// Only change the AOT snapshot, never live data. TLS placement needs to
/// know whether this same image is zero before lowering first-access code.
pub(crate) fn canonicalize_static(u: &mut Unit, id: u32, t: crate::types::TyId) -> Option<bool> {
    let layout = u.layout_of(t);
    let mut image = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()?;
    if image.len() < layout.size as usize { return None; }
    if image.iter().all(|&b| b == 0) { return Some(true); }
    crate::ctfe::zero_undefined(u, t, image.as_mut_ptr() as u64);
    // Wasm LazyKey has an UnsafeCell<MaybeUninit<T>> and a state byte.
    // Its payload becomes initialized only on the first get.
    if let crate::types::TyKind::Adt(def, ..) = *u.tcx.tys.kind(t) {
        let krate = &u.prog.crates[u.prog.def(def).krate as usize];
        if u.prog.syms.str(u.prog.def(def).name) == "LazyKey"
            && u.prog.def_path(def) == "std::thread::local::LazyKey"
            && krate.cfg.holds("target_family=wasm")
            && layout.fields.len() == 2 && image.get(layout.fields[1] as usize) == Some(&0)
        {
            image.fill(0);
        }
    }
    let zero = image.iter().all(|&b| b == 0);
    u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).insert(id, image);
    Some(zero)
}

fn canonicalize_statics(u: &mut Unit, cursor: &mut usize) {
    let end = u.syms.len();
    for i in *cursor..end {
        let id = i as u32;
        let Some(&crate::syms::SymKind::Static(d)) = u.syms.kind_ref(id) else { continue };
        if u.tls_places.contains_key(&d) { continue; }
        let Some(t) = u.tcx.const_ty(&u.prog, d) else { continue };
        canonicalize_static(u, id, t);
    }
    *cursor = end;
}

/// `wasm-aot <step> <done> <total>` lines for a build bar, about every 50 ms, under
/// `RELAX_WASM_PROGRESS`. The workers of a parallel step share one: each counts its
/// items and only a count that crosses a multiple of 64 reads the clock. A total of
/// zero is unknown and the line carries the count alone.
pub(super) struct Ticker {
    step: String,
    total: usize,
    on: bool,
    done: std::sync::atomic::AtomicUsize,
    started: std::time::Instant,
    /// Milliseconds after `started` of the last line.
    told: std::sync::atomic::AtomicU64,
}

impl Ticker {
    const EVERY_MS: u64 = 50;

    /// Says the step began, at zero of `total`.
    pub(super) fn new(step: impl Into<String>, total: usize) -> Self {
        let t = Self { step: step.into(), total, on: std::env::var_os("RELAX_WASM_PROGRESS").is_some(),
            done: Default::default(), started: std::time::Instant::now(), told: Default::default() };
        t.tell(0);
        t
    }

    pub(super) fn tick(&self) { self.add(1); }

    pub(super) fn add(&self, n: usize) {
        if !self.on { return; }
        let before = self.done.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        self.paced(before, before + n);
    }

    /// The count is at least `n`: for a step that knows its count between batches.
    pub(super) fn reach(&self, n: usize) {
        if !self.on { return; }
        let before = self.done.fetch_max(n, std::sync::atomic::Ordering::Relaxed);
        if n > before { self.paced(before, n); }
    }

    /// Says the count as it stands, however recent the last line.
    pub(super) fn finish(&self) { self.tell(self.done.load(std::sync::atomic::Ordering::Relaxed)); }

    fn paced(&self, before: usize, done: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        if before / 64 == done / 64 && done != self.total { return; }
        let now = self.started.elapsed().as_millis() as u64;
        let told = self.told.load(Relaxed);
        if now < told + Self::EVERY_MS && done != self.total { return; }
        // One worker of those that saw the same deadline says it.
        if self.told.compare_exchange(told, now.max(told + 1), Relaxed, Relaxed).is_ok() { self.tell(done); }
    }

    fn tell(&self, done: usize) {
        if !self.on { return; }
        if self.total == 0 { println!("wasm-aot {} {done}", self.step); }
        else { println!("wasm-aot {} {} {}", self.step, done.min(self.total), self.total); }
    }
}

pub(super) fn link(u: &mut Unit, roots: BTreeMap<String, DefId>, opts: &StaticWasmOptions) -> Result<wasm::Output, String> {
    let started = std::time::Instant::now();
    let trace = std::env::var_os("RELAX_WASM_TIMES").is_some();
    let progress = std::env::var_os("RELAX_WASM_PROGRESS").is_some();
    let phase = |label: &str| {
        if progress { println!("wasm-aot {label}"); }
        if trace {
            eprintln!("wasm {:.3}s {label} {} MiB", started.elapsed().as_secs_f64(), crate::memstat::resident() >> 20);
        }
    };
    phase("start");
    u.aux = true;
    // Never capture compiler work. The byte interpreter handles 64-bit
    // initializers. On wasm32 Relax uses separate constant-evaluation twins.
    u.wasm_export_id = 0;
    u.cache_target_only = opts.memory64;
    if !opts.memory64 {
        // The evaluator needs addresses for linker-defined statics before
        // layout. Only their symbols survive into the target module.
        crate::web::set_embedder_symbols(|name| {
            if !matches!(name, b"__stack_low" | b"__stack_high") { return None; }
            let top = crate::web32::rt_w32_stack(0);
            let (_, low) = crate::web32::ss_save();
            Some(if name == b"__stack_low" { low } else { top } as usize)
        });
    }
    u.tier1 = None;
    let mut cache = incremental::Cache::new(u, opts, &roots, trace);
    let exports: Vec<_> = roots.into_iter().map(|(name, d)| (name, u.fn_id(FnKey::Inst(d, Vec::new())))).collect();
    let mut work: Vec<_> = exports.iter().map(|r| r.1).collect();
    let diagnostics = opts.no_location_detail.then(|| CompactDiagnostics::new(u));
    if let Some(cache) = &cache {
        if let Some(out) = cache.try_link(u, opts, diagnostics.as_ref(), phase) { return Ok(out); }
    }
    phase("discover");
    let mut graph = graph::Graph::default();
    let mut data_seen = HashSet::new();
    let mut report = KernelAuditReport::default();
    let workers = wasm::jobs();
    let mut seen = Vec::new();
    let mut batch = Vec::new();
    let mut pending = Vec::new();
    let mut type_time = std::time::Duration::ZERO;
    let mut lower_time = std::time::Duration::ZERO;
    let mut checkpoint = 0;
    let mut symbol_cursor = 0;
    // The number of reachable bodies isn't known until discovery finishes.
    let found = Ticker::new("functions", 0);
    // Runtime slot IDs are internal. Use first discovery in the optimized
    // graph for inlining and layout, independently of worker completion.
    while !work.is_empty() {
        seen.resize(u.fns.len(), false);
        while let Some(id) = work.pop() {
            let Some(visited) = seen.get_mut(id as usize) else { return Err(format!("unresolved function slot {id}")) };
            if std::mem::replace(visited, true) { continue; }
            pending.push(Pending { id, body: None, lowered: None, retry: false });
            if pending.len() == 512 { break; }
        }
        let t = std::time::Instant::now();
        front_work(u, &mut pending, workers, |u, p| {
            p.body = match u.fns[p.id as usize].key() {
                FnKey::Inst(d, args) => crate::typeck::try_codegen_body(&u.prog, &u.tcx, *d, args),
                // A retained parent has already run the owner-side static pass.
                FnKey::Closure(file, _, parent) => u.body_of(*parent, *file).cloned(),
                _ => None,
            };
        });
        type_time += t.elapsed();
        let t = std::time::Instant::now();
        for p in &pending {
            let Some(body) = &p.body else { continue };
            if let Some(e) = body.errors.first() { return Err(format!("{}: {e}", u.fns[p.id as usize].name())); }
            if matches!(u.fns[p.id as usize].key(), FnKey::Closure(..)) { continue; }
            if let Some(c) = &mut cache { c.seed(u, p.id, body); }
            // Initializers and TLS layout are owner operations. Keep their
            // order independent of the order of the body resolution table.
            let mut statics = Vec::new();
            for r in body.res.values() {
                if let crate::typeck::Res::Def(d) = r {
                    if u.prog.def(*d).kind == DefKind::Static { statics.push(*d); }
                }
            }
            statics.sort_unstable_by_key(|d| d.0);
            statics.dedup();
            for d in statics {
                if u.static_addr(d) == 0 { return Err(format!("cannot initialize {}", u.prog.def_path(d))); }
                let def = u.prog.def(d);
                let ast = &u.prog.files[def.file as usize].ast;
                if u.prog.crates[def.krate as usize].cfg.holds("target_feature=atomics")
                    && crate::lang_items::has_attr(&u.prog, def.file, ast.list(ast.item(def.item).attrs), "thread_local") {
                    u.thread_local_place(d).ok_or("cannot place thread-local static")?;
                }
            }
        }
        front_work(u, &mut pending, workers, |u, p| lower_checked(u, p, opts, diagnostics.as_ref()));
        for p in pending.drain(..) {
            let id = p.id;
            let f = lower(u, p, opts, diagnostics.as_ref(), &mut report)
                .map_err(|e| format!("{}: {e}", u.fns[id as usize].name()))?;
            batch.push((id, f, Ok(()), None));
        }
        canonicalize_statics(u, &mut symbol_cursor);
        lower_time += t.elapsed();
        let options = &u.prog.session.options;
        let ro = super::ro_reader(u);
        wasm::parallel_mut(&mut batch, workers, |_, (id, f, check, node)| {
            optimize_static_body(options, ro, f, opts);
            *check = f.verify();
            *node = Some(graph::Node::pack(*id, f));
        });
        for (id, f, check, node) in batch.drain(..) {
            check?;
            direct_calls(&f, &mut work);
            address_taken(u, [&f], &mut work, &mut data_seen);
            graph.insert(u, id, &f, node.unwrap());
        }
        found.reach(graph.order.len());
        if graph.order.len() - checkpoint >= 32768 {
            if let Some(_guard) = crate::jit::front_try_write() {
                // A closure can recover a retired parent through closure_parent_body.
                u.bodies.clear();
                u.tcx.precompile_wave_checkpoint(crate::check::check_solver_cap_bytes());
                checkpoint = graph.order.len();
            }
        }
    }
    found.finish();
    phase("closure");
    if trace {
        let bytes = graph.bytes();
        eprintln!("{} workers, {} functions, {} slots, {:.3}s checking, {:.3}s lowering, {} MiB RIR",
            workers, graph.order.len(), u.fns.len(), type_time.as_secs_f64(), lower_time.as_secs_f64(), bytes >> 20);
    }
    let mut module = new_module(opts);
    if opts.custom_sections { super::sections::emit(u, &mut module)?; }
    if let Some(f) = u.fns.iter().find(|f| f.is_compiled() && !matches!(*f.key(), FnKey::Ctfe(_))) {
        return Err(format!("unexpected runtime compilation of {}", f.name()));
    }
    u.flush_query_errors(true);
    if !u.errors.is_empty() { return Err(u.errors.join("\n")); }
    // After the last CTFE root no closure needs its typed parent. Retire
    // derived query tables before allocating whole-module analysis state.
    if let Some(_guard) = crate::jit::front_try_write() {
        u.bodies.clear();
        u.tcx.retire_settled();
        u.tcx.retire_extra_memos();
        crate::memstat::release_unused_heap_pages();
    }
    phase("retire");
    if opts.opt_objective == OptObjective::SizeCompressed && opts.module_inline {
        let keep: Vec<_> = exports.iter().map(|r| r.1).collect();
        if let Some(c) = &mut cache { c.begin(u, &graph); }
        graph.inline(u, opts, &keep, workers, cache.as_mut(), phase);
        if opts.optimize_loops() {
            let ro = super::ro_reader(u);
            let ro = cache.as_ref().map_or(ro, |c| c.reader(ro));
            graph.optimize_loops(u, ro, workers, cache.is_some());
            phase("loops");
        }
        if let Some(c) = &mut cache {
            phase("optimized");
            c.snapshot(&graph, &exports);
        }
    }
    let ro = super::ro_reader(u);
    let ro = cache.as_ref().map_or(ro, |c| c.reader(ro));
    phase("assemble");
    let (mut discovery, mut funcs) = graph.finish(workers);
    // The packed closure and per-level scratch no longer overlap ABI and emission.
    crate::memstat::release_unused_heap_pages();
    if opts.opt_objective == OptObjective::SizeCompressed {
        let mut keep: Vec<_> = exports.iter().map(|r| r.1).collect();
        // Callers can change signature together. Exports and callbacks cannot.
        address_taken(u, funcs.values().map(Box::as_ref), &mut keep, &mut HashSet::new());
        let keep = keep.into_iter().collect();
        if !opts.memory64 && opts.wasm.panic_abort {
            if let Some(c) = &mut cache { c.keep(&keep); }
            promote(&u.prog.session.options, opts, &mut funcs, &keep, ro);
        }
        if opts.merge_similar {
            let mut next = u.fns.len() as u32;
            let mut merged = funcs.into_iter().map(|(id, f)| (id, *f)).collect();
            super::merge_bodies(u, &mut merged, keep, &mut next, true);
            funcs = merged.into_iter().map(|(id, f)| (id, Box::new(f))).collect();
        }
    }
    phase("abi");
    discovery.retain(|id| funcs.contains_key(id));
    if opts.merge_similar {
        discovery.extend(funcs.keys().copied().filter(|&id| id as usize >= u.fns.len()));
    }
    let linked = Ticker::new("link", discovery.len());
    for &id in &discovery {
        funcs[&id].verify()?;
        module.reserve_func(id);
        linked.tick();
    }
    phase("data");
    for (name, id) in exports { module.export_func(id, &name); }
    let mut p = place_symbols(u, &mut module, discovery.iter().map(|id| &*funcs[id]), opts.wasm.panic_abort, opts.wasm.shared_max_pages.is_none())?;
    if let Some(path) = &opts.splash_record {
        super::splash_blank(path.to_str().ok_or("non-UTF8 Splash record path")?, &mut p.images);
    }
    if let Some(c) = &mut cache {
        if c.placement(u, &module, &p, &discovery, &funcs).is_none() { cache = None; }
    }
    for (id, mut bytes) in p.images {
        // Promoted values can be initialized by a later constructor.
        // Clear their padding once, after all such writes are final.
        if matches!(u.syms.kind_ref(id), Some(crate::syms::SymKind::Rw(_))) {
            let start = u.syms.addr(Sym::new(id));
            if let Some((_, crate::syms::DataKind::Typed(t))) = crate::syms::image_kind(u, start) {
                if bytes.len() < u.layout_of(t).size as usize { return Err(format!("truncated promoted object {id}")); }
                crate::ctfe::zero_undefined(u, t, bytes.as_mut_ptr() as u64);
            }
        }
        if let Some(c) = &mut cache { c.image(p.placed[&id], &bytes); }
        module.data_at(p.placed[&id], bytes);
    }
    if opts.optimize_loops() { loop_opt::lower_copies(&mut funcs, &p.link)?; }
    for (id, f) in funcs { module.add_owned_func(id, *f); }
    // The module now owns the bodies inline. Release the old individual boxes.
    crate::memstat::release_unused_heap_pages();
    phase("place");
    let mut out = module.finish_with_ro(&u.prog.session.options, &p.link, Some(ro));
    phase("emit");
    validate(&out, p.n_unlinked, true, opts.web, |id| {
        if (id as usize) < u.fns.len() { crate::syms::stable_fn_name(u, id) } else { format!("slot {id}") }
    })?;
    host_exports(&mut out, opts)?;
    if let Some(c) = cache { c.publish(); phase("cache publish"); }
    Ok(out)
}

struct CompactDiagnostics {
    unknown: Sym,
    helpers: Vec<(u32, u32)>,
}

impl CompactDiagnostics {
    fn new(u: &Unit) -> Self {
        let helper = |name| u.core_path(&["web_runtime", name]).map(|d| u.fn_id(FnKey::Inst(d, Vec::new())));
        let helpers = [("panic_site", "panic_site_noloc"), ("panic_bounds", "panic_bounds_noloc")]
            .into_iter().filter_map(|(full, short)| Some((helper(full)?, helper(short)?))).collect();
        Self { unknown: crate::lower::location_const(u, "", 0, 0), helpers }
    }

    // Rewrite before constant loads fold and before link walks direct calls.
    // The adapters themselves must still call the original six-argument bodies.
    fn rewrite(&self, u: &Unit, id: u32, f: &mut Func) {
        use relax_backend::rir::Callee;
        if self.helpers.iter().any(|&(_, short)| short == id) { return; }
        let mut removed_args = false;
        for bi in 0..f.blocks.len() {
            for inst in &mut *f.blocks.insts_mut(bi) {
                match inst {
                    Inst::Addr(_, s) => {
                        // lower::location_const gives only Location objects this identity.
                        if let Some(crate::syms::SymKind::Data(i)) = u.syms.kind(s.id) {
                            if u.syms.obj_name(i).is_some_and(|n| n.starts_with("loc:")) {
                                *s = self.unknown.plus(s.off);
                            }
                        }
                    }
                    _ if let Some(relax_backend::rir::CallRef { callee: Callee::Fn(target), args, .. }) = f.ops.as_call(inst) && args.len() == 6 => {
                        if let Some(&(_, short)) = self.helpers.iter().find(|&&(full, _)| full == target) {
                            f.ops.edit_call(inst, |callee, args, _| {
                                *callee = Callee::Fn(short);
                                args.truncate(2);
                            });
                            removed_args = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if removed_args { passes::dce(f); }
    }
}

/// A trace can only call previously captured bodies. File literals
/// can also be used by the program, so only rewrite the diagnostic operands.
pub(super) fn strip_locations(u: &Unit, funcs: &mut BTreeMap<u32, Func>) {
    use relax_backend::rir::{CallRef, Callee, Cls};
    let locations: HashSet<_> = u.locations.lock().unwrap_or_else(|e| e.into_inner())
        .values().map(|&a| u.data_sym(a).id).collect();
    let unknown = crate::lower::location_const(u, "", 0, 0);
    let file = u.lit_sym(b"\0");
    let helpers: Vec<_> = ["panic_site", "panic_bounds"].into_iter()
        .filter_map(|name| u.core_path(&["web_runtime", name])).collect();
    let sites: HashSet<_> = u.fns.iter().enumerate().filter_map(|(id, f)| match f.key() {
        FnKey::Inst(d, _) if helpers.contains(d) => Some(id as u32),
        _ => None,
    }).collect();
    for f in funcs.values_mut() {
        let mut changed = false;
        for bi in 0..f.blocks.len() {
            let mut panic = false;
            for inst in &mut *f.blocks.at_mut(bi).insts_mut() {
                match inst {
                    Inst::Addr(_, s) if locations.contains(&s.id) => *s = unknown.plus(s.off),
                    _ if let Some(CallRef { callee: Callee::Fn(id), .. }) = f.ops.as_call(inst) && sites.contains(&id) => panic = true,
                    _ => {}
                }
            }
            if !panic { continue; }
            // Location::file_as_c_str requires the trailing nul, even for "".
            let (ptr, len, zero) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            let mut b = f.blocks.at_mut(bi);
            for inst in &mut *b.insts_mut() {
                if matches!(f.ops.as_call(inst), Some(CallRef { callee: Callee::Fn(id), args, .. }) if sites.contains(&id) && args.len() == 6) {
                    f.ops.edit_call(inst, |_, args, _| args[2..].copy_from_slice(&[ptr, len, zero, zero]));
                }
            }
            b.splice(..0, [Inst::Addr(ptr, file), Inst::Iconst(len, 1), Inst::Iconst(zero, 0)], 0);
            changed = true;
        }
        if changed { passes::dce(f); }
    }
}

struct Pending {
    id: u32,
    body: Option<Arc<crate::typeck::Body>>,
    lowered: Option<Result<Func, String>>,
    retry: bool,
}

// Assembly is disabled for this target. The assembler dialect is inert.
const DIALECT: (asm::TargetArch, asm::Format) = (asm::TargetArch::X64, asm::Format::Elf);

/// A worker can ask the owner for a constant. Keep serving requests until
/// the last shared front read ends, including during an unwind.
fn front_work(u: &Unit, pending: &mut [Pending], workers: usize, work: impl Fn(&Unit, &mut Pending) + Sync) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if workers == 1 || pending.len() < 2 {
        for p in pending { work(u, p); }
        return;
    }
    struct Done<'a>(&'a AtomicUsize);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            if self.0.fetch_sub(1, Ordering::Release) == 1 { crate::owner::wake(); }
        }
    }
    // The owner services CTFE requests once the first worker enters.
    let helpers = workers.min(pending.len().div_ceil(4));
    let left = AtomicUsize::new(pending.len().div_ceil(4));
    let front = &u.front;
    let batches = std::sync::Mutex::new(pending.chunks_mut(4));
    let panicked = std::sync::Mutex::new(None);
    let entered = std::sync::atomic::AtomicBool::new(false);
    let drain = |u: &Unit, owner: bool| loop {
        if owner && entered.load(Ordering::Acquire) { break; }
        let chunk = batches.lock().unwrap_or_else(|e| e.into_inner()).next();
        let Some(chunk) = chunk else { break };
        let _done = Done(&left);
        for p in chunk {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(u, p)));
            if let Err(e) = outcome {
                // A nested constant evaluation can defer to this outer
                // owner request. Its query was cancelled.
                if crate::preempt::is_preempted(&*e) || e.is::<crate::preempt::NeedsUnit>() || e.is::<crate::preempt::OwnerBusy>() {
                    p.retry = true;
                } else {
                    panicked.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
                }
            }
        }
    };
    crate::pool::scope(|scope| {
        for _ in 0..helpers {
            scope.spawn(|| {
                let read = crate::jit::front_read("wasm instances");
                entered.store(true, Ordering::Release);
                drain(read.unit_of(front), false);
            });
        }
        // Count chunks, not threads. The owner also drains work, including
        // when the pool has to defer starting a worker until scope exit.
        drain(u, true);
        crate::owner::pump_wait(&|| left.load(Ordering::Acquire) == 0);
    });
    if let Some(e) = panicked.into_inner().unwrap() { std::panic::resume_unwind(e); }
    for p in pending {
        if std::mem::take(&mut p.retry) { work(u, p); }
    }
}

fn lower_checked(u: &Unit, p: &mut Pending, opts: &StaticWasmOptions, diagnostics: Option<&CompactDiagnostics>) {
    let mut f = if let Some(body) = &p.body {
        let mut cx = crate::lower::Lcx::new(u, body, u.fns[p.id as usize].name().to_owned(), p.id);
        cx.asm_target = Some(DIALECT);
        cx.fold = false;
        match u.fns[p.id as usize].key() {
            FnKey::Closure(_, e, _) => cx.lower_closure_body(*e),
            _ => cx.lower_fn_body(body.def),
        }
        cx.finish();
        if let Some(e) = cx.errors.into_iter().next() {
            p.lowered = Some(Err(e));
            return;
        }
        let closures = !cx.new_closures.is_empty();
        let f = cx.f;
        if !closures { p.body = None; }
        f
    } else if let FnKey::Shim(shim) = u.fns[p.id as usize].key() {
        match crate::lower::shim_func(u, shim, p.id) {
            Ok(f) => f,
            Err(e) => { p.lowered = Some(Err(e)); return; }
        }
    } else { return };
    // Fold monomorphic branches before selecting the smaller
    // size-oriented pass sequence for the remaining graph.
    if !f.naked() {
        if opts.optimize_loops() { loop_opt::divide(&u.prog.session.options, &mut f); }
        passes::simplify(&u.prog.session.options, &mut f, None, true, true);
        passes::dce(&mut f);
    }
    p.lowered = Some(prepare(u, p.id, f, opts, diagnostics));
}

fn new_module(opts: &StaticWasmOptions) -> wasm::Module<'static> {
    let mut module = wasm::Module::new(wasm::Options {
        compressed_data: opts.opt_objective == OptObjective::SizeCompressed,
        memory64: opts.memory64, untraced_import: false, ..opts.wasm.clone()
    });
    if let Some(path) = &opts.cache_path { module.set_cache_path(path); }
    module
}

fn lower(u: &mut Unit, p: Pending, opts: &StaticWasmOptions, diagnostics: Option<&CompactDiagnostics>,
         report: &mut KernelAuditReport) -> Result<Func, String> {
    let id = p.id;
    if let Some(lowered) = p.lowered {
        if let Some(body) = p.body { u.put_body(id, body); }
        return lowered;
    }
    // Glue and retired closure parents need the owner-side target-only path.
    let f = Arc::unwrap_or_clone(aot_kernel::lower_instance(u, DIALECT, id, false, None, report)?.func);
    prepare(u, id, f, opts, diagnostics)
}

fn prepare(u: &Unit, id: u32, mut f: Func, opts: &StaticWasmOptions, diagnostics: Option<&CompactDiagnostics>) -> Result<Func, String> {
    // web_memory_ptr adds the host window base only on nonzero-base
    // hosts. Fold it before the size passes choose locals.
    let options = &u.prog.session.options;
    let mut rebased = false;
    for bi in 0..f.blocks.len() {
        for inst in &mut *f.blocks.insts_mut(bi) {
            if matches!(f.ops.as_call(inst), Some(relax_backend::rir::CallRef { callee: relax_backend::rir::Callee::Asm(a), .. }) if !f.ops.asm(a).is_empty()) {
                return Err("inline assembly (asm!) has no wasm form".into());
            }
            if let Inst::Addr(result, s) = *inst {
                if matches!(u.syms.kind(s.id), Some(crate::syms::SymKind::Rt("web_memory_base"))) {
                    *inst = Inst::Iconst(result, s.off);
                    rebased = true;
                }
            }
        }
    }
    if rebased && opts.opt_objective == OptObjective::Speed {
        passes::simplify(options, &mut f, None, true, true);
        passes::dce(&mut f);
    }
    f.set_baseline(false);
    f.set_full(true);
    prepare_body(u, &mut f, opts.wasm.panic_abort, opts.wasm.shared_max_pages.is_none());
    f.verify()?;
    if let Some(d) = diagnostics { d.rewrite(u, id, &mut f); }
    Ok(f)
}

fn promote(options: &crate::options::Options, opts: &StaticWasmOptions, funcs: &mut BTreeMap<u32, Box<Func>>,
           keep: &HashSet<u32>, ro: passes::RoReader) {
    super::abi_opt::promote(funcs, keep, 2, 3, |f| optimize_static_body(options, ro, f, opts));
    if opts.optimize_loops() { loop_opt::finish(funcs); }
}

pub(super) fn optimize_body(options: &crate::options::Options, reader: passes::RoReader, f: &mut Func, objective: OptObjective) {
    optimize_with(options, reader, f, objective, false);
}

fn optimize_static_body(options: &crate::options::Options, reader: passes::RoReader, f: &mut Func, opts: &StaticWasmOptions) {
    optimize_with(options, reader, f, opts.opt_objective, opts.optimize_loops());
}

fn optimize_with(options: &crate::options::Options, reader: passes::RoReader, f: &mut Func, objective: OptObjective, loops: bool) {
    use relax_codegen::opt;
    if objective == OptObjective::Speed {
        opt::opt_with_objective(options, f, objective);
    } else {
        if loops { loop_opt::divide(options, f); }
        let ro = Some(reader);
        super::resolve_fn_addresses(reader, f);
        opt::opt_with_objective_ro(options, f, objective, ro);
        if super::resolve_fn_addresses(reader, f) {
            opt::simplify_with_objective(options, f, ro, true, true, objective);
        }
    }
    if loops {
        // Expose comparisons and rotates before assigning inline prices.
        if f.blocks.len() > 1 && opt::inst_count(f) < 120 && opt::fold_small_sets(f) {
            passes::simplify(options, f, Some(reader), true, true);
        }
        if f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::IBin(relax_backend::rir::IOp::Or, ..))) {
            passes::combine_rotates(f);
        }
    }
    passes::live_dce(f);
    passes::dce(f);
    passes::relayout(f);
    if objective != OptObjective::Speed { passes::compact_vregs(f); }
}

fn count(input: &mut &[u8]) -> Result<usize, String> {
    let mut value = 0usize;
    for shift in (0..usize::BITS).step_by(7) {
        let Some((&b, rest)) = input.split_first() else { break };
        *input = rest;
        value |= usize::from(b & 127) << shift;
        if b < 128 { return Ok(value); }
    }
    Err("invalid Wasm section length".into())
}

fn section(bytes: &mut Vec<u8>, id: u8, body: &[u8]) {
    bytes.push(id);
    wasm::uleb(bytes, body.len() as u64);
    bytes.extend_from_slice(body);
}

/// Memory limits (flags, min, max): a shared memory's maximum is the configured one, any
/// maximum within the address space.
fn memory_limits(mut limits: &[u8], opts: &StaticWasmOptions) -> Result<(), String> {
    let (&flags, rest) = limits.split_first().ok_or("missing Wasm memory limits")?;
    limits = rest;
    let min = count(&mut limits)? as u64;
    let max = if flags & 1 != 0 { count(&mut limits)? as u64 } else { opts.wasm.shared_max_pages.unwrap_or(min) };
    if (flags & 2 != 0) != opts.wasm.shared_max_pages.is_some() || opts.wasm.shared_max_pages.is_some_and(|m| m != max) {
        return Err("unexpected Wasm memory sharing".into());
    }
    if max < min || max > if opts.memory64 { 1 << 48 } else { 1 << 16 } {
        return Err(format!("invalid Wasm memory limits: {min}..{max} pages"));
    }
    Ok(())
}

/// The limits of the memory import `env.memory` (after the function imports).
fn imported_memory_limits<'a>(mut body: &'a [u8]) -> Result<&'a [u8], String> {
    let name = |body: &mut &'a [u8]| -> Result<&'a [u8], String> {
        let len = count(body)?;
        let (name, rest) = body.split_at_checked(len).ok_or("truncated import name")?;
        *body = rest;
        Ok(name)
    };
    for _ in 0..count(&mut body)? {
        let (module, field) = (name(&mut body)?, name(&mut body)?);
        let (&kind, rest) = body.split_first().ok_or("missing import kind")?;
        body = rest;
        match kind {
            0 => { count(&mut body)?; }
            2 if (module, field) == (b"env".as_slice(), b"memory".as_slice()) => return Ok(body),
            _ => return Err("unexpected Wasm import".into()),
        }
    }
    Err("missing Wasm memory import".into())
}

/// Module emits table 0 iff used, with no maximum and an implicit export.
/// Its mutable stack pointer is global 0. Only adjust the two declarations,
/// preserving every function, element index and code-section byte.
pub(super) fn host_exports(out: &mut wasm::Output, opts: &StaticWasmOptions) -> Result<(), String> {
    let mut input = &out.bytes[8..];
    let mut prefix = out.bytes[..8].to_vec();
    let mut table = false;
    let mut has_table = false;
    loop {
        let (&id, mut body) = input.split_first().ok_or("missing Wasm export section")?;
        let size = count(&mut body)?;
        let (mut body, rest) = body.split_at_checked(size).ok_or("truncated Wasm section")?;
        // Even a module without any internal pointers can load kernels: a table before the
        // sections that follow it (memory, tag, globals, exports).
        if matches!(id, 5 | 13 | 6 | 7) && opts.export_table && !has_table {
            section(&mut prefix, 4, if opts.growable_table { &[1, 0x70, 0, 1] } else { &[1, 0x70, 1, 1, 1] });
            has_table = true;
        }
        match id {
            2 if opts.wasm.import_memory => {
                memory_limits(imported_memory_limits(body)?, opts)?;
                section(&mut prefix, 2, body);
            }
            4 => {
                let Some(mut limits) = body.strip_prefix(&[1, 0x70, 0]) else { return Err("unexpected Wasm table".into()) };
                let min = count(&mut limits)?;
                let mut decl = vec![1, 0x70, u8::from(!opts.growable_table)];
                wasm::uleb(&mut decl, min as u64);
                if !opts.growable_table { wasm::uleb(&mut decl, min as u64); }
                section(&mut prefix, 4, &decl);
                table = true;
                has_table = true;
            }
            5 => {
                memory_limits(body.get(1..).ok_or("missing Wasm memory limits")?, opts)?;
                section(&mut prefix, 5, body);
            }
            7 => {
                let n = count(&mut body)?;
                let mut exports = Vec::new();
                wasm::uleb(&mut exports, (n - usize::from(table) + usize::from(opts.export_table) + 1) as u64);
                for _ in 0..n {
                    let entry = body;
                    let len = count(&mut body)?;
                    let (name, tail) = body.split_at_checked(len).ok_or("truncated export name")?;
                    body = tail.get(1..).ok_or("missing export kind")?;
                    count(&mut body)?;
                    if name != b"__indirect_function_table" {
                        exports.extend_from_slice(&entry[..entry.len() - body.len()]);
                    }
                }
                let mut export = |name: &str, kind| {
                    wasm::uleb(&mut exports, name.len() as u64);
                    exports.extend_from_slice(name.as_bytes());
                    exports.extend_from_slice(&[kind, 0]);
                };
                if opts.export_table { export("__indirect_function_table", 1); }
                export("__stack_pointer", 3);
                section(&mut prefix, 7, &exports);
                let old = out.bytes.len() - rest.len();
                let stats = &mut out.stats;
                for (_, start, len) in stats.fn_ranges.iter_mut().chain(&mut stats.fn_alias_ranges) {
                    if *len != 0 { *start = *start - old + prefix.len(); }
                }
                stats.other = stats.other + prefix.len() - old;
                out.bytes.splice(..old, prefix);
                stats.total = out.bytes.len();
                return Ok(());
            }
            _ => section(&mut prefix, id, body),
        }
        input = rest;
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "static_aot_tests.rs"]
mod tests;
