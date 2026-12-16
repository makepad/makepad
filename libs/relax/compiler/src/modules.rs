
use crate::jit::{self, FnKey, Unit};
use crate::program::{DefId, DefKind};
use crate::types::TyKind;
use std::sync::Arc;

struct Module {
    name: String,
    krate: u32,
    /// the module's root file as it runs (hot reload makes new versions)
    file: u32,
    path: String,
    defs: Vec<DefId>,
    gen: u32,
    alive: bool,
    /// sandboxed: its arena and its host wrapper crate (exports are the wrapper's fns)
    arena: Option<Arc<crate::sandbox::Arena>>,
    wrapper: Option<u32>,
    /// Wrappers generated on demand for exports added by streaming.
    extra_exports: Vec<(String, u32)>,
    /// exports the wrapper could not offer, with why
    skipped: Vec<String>,
}

static MODULES: relax_session::sync::Mutex<Vec<Module>> = relax_session::sync::Mutex::new(Vec::new());

/// The crates of run-time modules (from their front end on, before their code compiles): their code
/// goes into the module's own code group (invalid.rs), made inaccessible when it is unloaded.
static MODULE_CRATES: relax_session::sync::Mutex<Vec<u32>> = relax_session::sync::Mutex::new(Vec::new());
static ANY_MODULE_CRATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn module_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_MODULE_TRACE").is_some())
}

fn note_module_crate(krate: u32) {
    let mut v = MODULE_CRATES.lock().unwrap_or_else(|e| e.into_inner());
    if !v.contains(&krate) {
        crate::zone_alloc::kept_with(|| v.push(krate));
    }
    ANY_MODULE_CRATE.store(true, std::sync::atomic::Ordering::Release);
}

/// Whether any module crate exists (one atomic load: this sits on every install's path).
pub(crate) fn any_module_crate() -> bool {
    ANY_MODULE_CRATE.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn is_module_crate(krate: u32) -> bool {
    MODULE_CRATES.lock().unwrap_or_else(|e| e.into_inner()).contains(&krate)
}

thread_local! {
    static LAST_ERROR: std::cell::RefCell<String> = Default::default();
}

fn set_error(e: String) {
    LAST_ERROR.with(|l| *l.borrow_mut() = e);
}

fn handle(idx: usize, gen: u32) -> u64 {
    ((gen as u64) << 32) | (idx as u64 + 1)
}

fn unhandle(h: u64) -> Option<(usize, u32)> {
    let idx = (h & 0xffff_ffff) as usize;
    if idx == 0 {
        return None;
    }
    Some((idx - 1, (h >> 32) as u32))
}

unsafe fn bytes<'a>(p: *const u8, n: usize) -> &'a [u8] {
    if p.is_null() || n == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(p, n)
    }
}

/// Std paths a sandboxed module may not reach (hotreload.md §12.2): OS access, threads, raw
/// memory. Everything else of core/alloc/std is allowed; the running program's crates the host
/// names as dependencies are its API.
const DENIED: &[&str] = &[
    "std::fs", "std::net", "std::process", "std::thread", "std::env", "std::os", "std::io", "std::ffi", "std::alloc", "alloc::alloc",
    "core::ptr", "std::ptr", "core::intrinsics", "core::arch", "std::arch", "core::mem::transmute", "std::mem::transmute",
    "core::mem::transmute_copy", "std::panic::set_hook", "std::panic::take_hook", "std::time::Instant", "std::time::SystemTime",
    "std::sync", "core::sync", "alloc::sync", "std::relax", "core::hint::unreachable_unchecked", "core::slice::from_raw_parts",
    "core::str::from_utf8_unchecked", "core::cell::UnsafeCell",
];

/// The arguments a body owner is checked at, its own parameters: a fn's from its signature
/// (borrowck::identity_args), a const's, static's or associated const's from its generics (they
/// have no fn signature, and their bodies were never type-checked here).
pub(crate) fn owner_identity_args(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: DefId) -> Option<Vec<crate::types::TyId>> {
    match prog.def(d).kind {
        DefKind::Const | DefKind::AssocConst | DefKind::Static => Some(tcx.generic_indices_of(prog, d).identity_types_consts(&tcx.tys)),
        _ => crate::borrowck::identity_args(tcx, prog, d),
    }
}

/// The first crate of a module load whose front end runs with the refusal on (u32::MAX: none):
/// the crates it adds are a sandboxed module's before the load registers them as one, and an
/// initializer of theirs that the front end evaluates passes `initializer_refusal` first.
static CHECKING_FROM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// Whether a module load's front end with the refusal on is running (one atomic load: run_init
/// asks before every initializer).
pub(crate) fn checking_front() -> bool {
    CHECKING_FROM.load(std::sync::atomic::Ordering::Acquire) != u32::MAX
}

/// What `initializer_refusal` refused while a front end ran: the load's own errors, ahead of
/// those that follow from the missing values (a type whose array length could not be evaluated).
static FRONT_REFUSALS: relax_session::sync::Mutex<Vec<String>> = relax_session::sync::Mutex::new(Vec::new());

/// Ends a front end's CHECKING_FROM, whichever way it returns.
struct CheckingFront;
impl CheckingFront {
    fn begin(first_crate: u32) -> CheckingFront {
        FRONT_REFUSALS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        CHECKING_FROM.store(first_crate, std::sync::atomic::Ordering::Release);
        CheckingFront
    }

    /// The refusals so far, first, then the other errors not among them.
    fn lead(errs: Vec<String>) -> Vec<String> {
        let mut out = std::mem::take(&mut *FRONT_REFUSALS.lock().unwrap_or_else(|e| e.into_inner()));
        for e in errs {
            if !out.contains(&e) {
                out.push(e);
            }
        }
        out
    }
}
impl Drop for CheckingFront {
    fn drop(&mut self) {
        CHECKING_FROM.store(u32::MAX, std::sync::atomic::Ordering::Release);
        FRONT_REFUSALS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Syntax verdicts of a module crate's running files (the files of its modules now), kept: an
/// initializer evaluation asks again for every constant of the crate.
static SYNTAX_VERDICTS: relax_session::sync::Mutex<Vec<(u32, Vec<u32>, Vec<String>)>> = relax_session::sync::Mutex::new(Vec::new());

fn sandbox_syntax_kept(prog: &crate::program::Program, krate: u32) -> Vec<String> {
    let files: Vec<u32> = prog.mods.iter().filter(|m| m.krate == krate).map(|m| m.file).collect::<std::collections::BTreeSet<u32>>().into_iter().collect();
    if let Some(v) = SYNTAX_VERDICTS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, f, _)| *k == krate && *f == files) {
        return v.2.clone();
    }
    let out = sandbox_syntax(prog, krate);
    crate::zone_alloc::kept_with(|| SYNTAX_VERDICTS.lock().unwrap_or_else(|e| e.into_inner()).push((krate, files, out.clone())));
    out
}

/// What refuses a sandboxed module's const-context body (a const, static, associated const or
/// anonymous constant: an array length, a discriminant, a const parameter's default, a repeat
/// count) before anything evaluates it: its type errors, the refusal (its module's syntax, the
/// std paths its body reaches) and rustc's const check (check_consts: E0015 and the rest).
/// Empty: it may be evaluated.
pub(crate) fn const_body_refusal(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: DefId, args: &[crate::types::TyId]) -> Vec<String> {
    let def = prog.def(d);
    let state = crate::tcx::EvalState::new();
    let cx = crate::tcx::EvalCx::new(prog, tcx, crate::tcx::TypingEnv::fully_monomorphized(prog), &state);
    let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Vec<String> {
        let body = match def.kind {
            DefKind::AnonConst => (*tcx.typeck(prog, d)).clone(),
            DefKind::Const | DefKind::AssocConst | DefKind::Static => crate::typeck::checked_body(&cx, prog, tcx, d, args),
            _ => return Vec::new(),
        };
        if !body.errors.is_empty() {
            return body.errors.to_vec();
        }
        let mut out = sandbox_syntax_kept(prog, def.krate);
        out.extend(sandbox_paths(prog, tcx, &[&body]));
        if !out.is_empty() {
            return out;
        }
        let errors = match (def.kind, prog.def_node(d)) {
            (DefKind::AnonConst, Some((_, relax_front::def_collector::NodeId::AnonConst(expr)))) => crate::borrowck::check_anon_const(&cx, prog, tcx, &body, expr),
            (DefKind::AnonConst, _) => Vec::new(),
            _ => {
                let v = crate::borrowck::check_body(&cx, prog, tcx, &body);
                let mut errors: Vec<String> = v.errors.iter().map(|e| e.one_line()).collect();
                errors.extend(v.unchecked.iter().chain(&v.unsupported).map(|x| format!("not borrow-checked: {x}")));
                return errors;
            }
        };
        errors.iter().map(|e| e.one_line()).collect()
    }));
    checked.unwrap_or_else(|_| vec![format!("internal compiler error checking {} -- Relax bug, report it", prog.def_path(d))])
}

/// `const_body_refusal` for an initializer the JIT is about to evaluate (jit.rs run_init), when
/// it is a sandboxed module's -- one being loaded, or loaded -- and the refusal is on. None: it
/// may run.
pub(crate) fn initializer_refusal(u: &Unit, d: DefId, args: &[crate::types::TyId]) -> Option<Vec<String>> {
    let krate = u.prog.def(d).krate;
    let loading = krate >= CHECKING_FROM.load(std::sync::atomic::Ordering::Acquire);
    if !loading && (u.prog.session.options.sandbox_nocheck || !crate::sandbox::is_sandboxed_crate_key(&u.sandbox, &u.prog, &FnKey::Inst(d, args.to_vec()))) {
        return None;
    }
    let errs = const_body_refusal(&u.prog, &u.tcx, d, args);
    if loading && !errs.is_empty() {
        crate::zone_alloc::kept_with(|| {
            let mut kept = FRONT_REFUSALS.lock().unwrap_or_else(|e| e.into_inner());
            for e in &errs {
                if !kept.contains(e) {
                    kept.push(e.clone());
                }
            }
        });
    }
    (!errs.is_empty()).then_some(errs)
}

/// The sandbox's compile-time refusal (§12.2) over a loaded module: syntax that escapes the
/// language's safety (after macro expansion: the trees are expanded) and std paths outside
/// the allowed surface (resolved, never by spelling). One line per violation.
pub(crate) fn sandbox_check(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, krate: u32, bodies: &[&crate::typeck::Body]) -> Vec<String> {
    let mut out = sandbox_syntax(prog, krate);
    out.extend(sandbox_paths(prog, tcx, bodies));
    out
}

fn site_of(prog: &crate::program::Program, f: u32, pos: u32) -> String {
    let (l, c) = prog.files[f as usize].error_line_col(pos);
    format!("{}:{}:{}", prog.file_paths[f as usize], l, c)
}

/// The refusal's syntax half: the module's running files, every tree of them (needs no types, so
/// it runs before the module's bodies are type-checked).
fn sandbox_syntax(prog: &crate::program::Program, krate: u32) -> Vec<String> {
    use crate::ast::{ExprKind, ItemKind, Ty};
    let mut out = Vec::new();
    let at = |f: u32, pos: u32| site_of(prog, f, pos);
    // The running versions only. Do not rescan all defs for every retired stream prefix.
    // Retired and refused definitions remain in `defs` for old frames; their source must
    // not poison a later valid edit. Module records track the currently installed files.
    let files: std::collections::BTreeSet<u32> = prog.mods.iter().filter(|m| m.krate == krate).map(|m| m.file).collect();
    for &f in &files {
        let pf = &prog.files[f as usize];
        // every fn body, those the load skipped too: a `makepad run` parses a body a later parse
        // can do alone on its first need, into the part that continues the file's tree. All of
        // them are parsed here, before any of the module's code can run, and read with the tree.
        let _ = pf.part(&prog.crates[krate as usize].cfg);
        let ast = &pf.ast;
        let trees: Vec<&crate::ast::Ast> = std::iter::successors(Some(ast), |t| t.part.get().map(|p| &**p)).collect();
        // (the accessors of `ast` read the part's ids too)
        let tok = |i: u32| -> &[u8] { let t = pf.tok(i); pf.bytes(t.lo, t.hi) };
        for it in trees.iter().flat_map(|t| &t.items) {
            for a in ast.list(it.attrs) {
                let meta = a.meta_tokens(|i| pf.tok(i).kind);
                if meta.hi > meta.lo {
                    let n = tok(meta.lo);
                    if matches!(n, b"no_mangle" | b"export_name" | b"link" | b"link_section" | b"used" | b"naked" | b"link_name") {
                        out.push(format!("{}: `#[{}]` is not allowed in a sandboxed module -- remove it", at(f, it.lo), String::from_utf8_lossy(n)));
                    }
                }
            }
            let bad = match &it.kind {
                ItemKind::Fn(sig, _, _) if ast.fn_sig(*sig).unsafe_ => Some("`unsafe fn`"),
                ItemKind::Fn(sig, _, _) if ast.fn_sig(*sig).abi.is_some() => Some("an `extern` fn"),
                ItemKind::Impl(r) if ast.row(*r).unsafe_ && !ast.row(*r).builtin_derive => Some("`unsafe impl`"),
                ItemKind::Trait(r) if ast.row(*r).unsafe_ => Some("`unsafe trait`"),
                ItemKind::ForeignMod(..) => Some("an `extern` block"),
                ItemKind::Static(true, _, _) => Some("`static mut`"),
                ItemKind::Union(..) => Some("a `union`"),
                ItemKind::MacroRules(_) => None,
                _ => None,
            };
            if let Some(b) = bad {
                out.push(format!("{}: {} is not allowed in a sandboxed module -- use safe code and the host's API", at(f, it.lo), b));
            }
        }
        for e in trees.iter().flat_map(|t| &t.exprs) {
            match &e.kind() {
                ExprKind::Unsafe(_) => out.push(format!("{}: `unsafe` is not allowed in a sandboxed module -- use safe code and the host's API", at(f, e.lo))),
                ExprKind::Mac(m) if ast.row(*m).args != crate::ast::NO_MAC_ARGS && ast.mac_arg(ast.row(*m).args).asm.is_some() => {
                    out.push(format!("{}: `asm!` is not allowed in a sandboxed module", at(f, e.lo)))
                }
                _ => {}
            }
        }
        if trees.iter().flat_map(|t| &t.tys).any(|t| matches!(t, Ty::Ptr(..))) {
            out.push(format!("{}: raw pointers are not allowed in a sandboxed module -- use references", at(f, 0)));
        }
        // built-in macros that read the host's files or environment (expanded before the tree):
        // the file's tokens with its expansions, then those of its lazily parsed bodies
        let part_toks = pf.parts().flat_map(|p| p.toks.iter().enumerate().map(move |(j, t)| (p.tok_base + j as u32, t)));
        for (i, t) in pf.toks.iter().enumerate().map(|(i, t)| (i as u32, t)).chain(part_toks) {
            let w = pf.bytes(t.lo, t.hi);
            if matches!(w, b"include_bytes" | b"include_str" | b"include" | b"env" | b"option_env" | b"asm" | b"global_asm") && tok(i + 1) == b"!" {
                out.push(format!("{}: `{}!` is not allowed in a sandboxed module", at(f, t.lo), String::from_utf8_lossy(w)));
            }
        }
    }
    out
}

/// The refusal's path half: resolved uses of std outside the allowed surface in `bodies`.
fn sandbox_paths(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, bodies: &[&crate::typeck::Body]) -> Vec<String> {
    let mut out = Vec::new();
    let at = |f: u32, pos: u32| site_of(prog, f, pos);
    // resolved uses of std outside the allowed surface
    let std_crates: Vec<u32> = (0..prog.crates.len() as u32).filter(|&c| matches!(prog.syms.str(prog.crates[c as usize].name), "core" | "alloc" | "std" | "proc_macro")).collect();
    for b in bodies {
        let mut uses: Vec<(u32, DefId)> = Vec::new();
        for (k, r) in &b.res {
            if let crate::typeck::Res::Def(d) = r {
                uses.push((*k, *d));
            }
        }
        for (k, m) in &b.methods {
            uses.push((*k, m.def));
        }
        for (k, d) in uses {
            if (d.0 as usize) >= prog.defs.len() || !std_crates.contains(&prog.def(d).krate) {
                continue;
            }
            // an associated item is named through its impl's self type (`std::time::Instant::now`)
            let def = prog.def(d);
            let path = if def.parent.0 != u32::MAX && (def.parent.0 as usize) < prog.defs.len() && prog.def(def.parent).kind == DefKind::Impl {
                match tcx.impl_self(prog, def.parent) {
                    Some(st) => format!("{}::{}", crate::typeck::type_name(prog, tcx, st), prog.syms.str(def.name)),
                    None => prog.def_path(d),
                }
            } else {
                prog.def_path(d)
            };
            if path == "std::relax::Host" { continue; }
            if let Some(p) = DENIED.iter().find(|p| path == **p || path.starts_with(&format!("{}::", p))) {
                let pos = if (k as usize) < prog.files[b.file as usize].ast.exprs.len() { prog.files[b.file as usize].ast.exprs[k as usize].lo } else { 0 };
                let line = format!("{}: `{}` is not available to sandboxed modules ({}) -- use the host's API", at(b.file, pos), path, p);
                if !out.contains(&line) {
                    out.push(line);
                }
            }
        }
    }
    out
}

/// A crate to add to the running program.
pub(crate) struct NewCrate {
    pub name: String,
    pub path: String,
    pub edition: u16,
    pub cfg: crate::cfg::CfgSet,
    /// (extern name, dependency)
    pub deps: Vec<(String, Dep)>,
    pub proc_macro: bool,
}

/// What a new crate depends on.
#[derive(Clone, Copy)]
pub(crate) enum Dep {
    /// a crate of the program (std crates included, and the crates a domain load added before)
    Existing(u32),
}

/// What `add_crates` put in the program.
pub(crate) struct Added {
    /// crate index of each new crate, in batch order
    pub crates: Vec<u32>,
    pub defs: Vec<DefId>,
    /// the program's counts before the load
    pub d0: usize,
    pub e0: usize,
    pub f0: usize,
    /// diagnostics of the new crates
    pub errs: Vec<String>,
}

/// Loads `new` (in order) into the running program on the owner thread: parse and collect each
/// crate, resolve the imports it added, collect its declarations. Macros expand as for any load
/// (the macro world builds on the first need). The program stays consistent on an error in the
/// load itself (`Err`); diagnostics of the new files come back in `Added::errs` for the caller to
/// refuse the load or not. `tolerant` (an app's crates: a boot goes on after unresolved imports):
/// the declarations are collected whatever the diagnostics.
pub(crate) unsafe fn add_crates(up: *mut Unit, new: &[NewCrate], tolerant: bool, domain: Option<crate::domain::DomainId>) -> Result<Added, Vec<String>> {
    let u = &mut *up;
    let tr = module_trace();
    let mut marks: Vec<(&str, std::time::Instant)> = vec![("", std::time::Instant::now())];
    let d0 = u.prog.defs.len();
    let i0 = u.prog.imports.len();
    let e0 = u.prog.errors.len();
    let f0 = u.prog.files.len();
    let mut crates: Vec<u32> = Vec::new();
    {
        let _fw = jit::front_write();
        crate::run::preserve_collected_boot(u);
        u.tcx.collect_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        u.publish_owner_verdicts();
        // parsed on this thread (no parse workers for one small crate)
        let single_before = crate::preload::SINGLE.with(|s| s.replace(true));
        let mut failed = None;
        for (done, nc) in new.iter().enumerate() {
            if domain.is_some() { crate::run_state::progress(domain, crate::run_state::Phase::Parse,
                Some(done as u64), Some(new.len() as u64), &nc.name); }
            let mut dep_list = Vec::new();
            for (n, d) in &nc.deps {
                let Dep::Existing(k) = *d;
                dep_list.push((u.prog.syms.intern(n), k));
            }
            let first = u.prog.crates.len();
            let loaded = u.prog.load_crate_deferred(&nc.name, &nc.path, nc.edition, nc.cfg.clone(), dep_list);
            for k in first..u.prog.crates.len() {
                u.prog.crates[k].proc_macro = nc.proc_macro;
            }
            match loaded {
                Ok(k) => {
                    crates.push(k);
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        // as it was: a world build's single-thread load may hold it (pmhost SingleLoad)
        crate::preload::SINGLE.with(|s| s.set(single_before));
        marks.push(("parse", std::time::Instant::now()));
        if let Some(e) = failed {
            u.prog.reclaim_caches();
            return Err(vec![e]);
        }
        u.prog.resolve_imports_added(i0, d0);
        marks.push(("resolve", std::time::Instant::now()));
        // the caches resolve_imports cleared (front-end write lock on owner thread: no reader)
        u.prog.reclaim_caches();
        marks.push(("reclaim", std::time::Instant::now()));
    }
    let defs: Vec<DefId> = (d0 as u32..u.prog.defs.len() as u32).map(DefId).collect();
    // resolve_imports retries every import still open in the running program and reports the
    // ones that stay open again: the program's own (e.g. items of a derive that failed in the
    // host) are not the module's errors. Only diagnostics in the module's files refuse it.
    let mine: Vec<String> = (f0..u.prog.files.len()).map(|f| u.prog.file_paths[f].clone()).collect();
    let mut errs: Vec<String> = u.prog.errors[e0..].iter().filter(|e| mine.iter().any(|p| e.starts_with(p.as_str()))).cloned().collect();
    {
        // (Program.errors is read off the owner under a front read: a mid-run encode)
        let _fw = jit::front_write();
        u.prog.errors.truncate(e0);
        u.prog.errors.extend(errs.iter().cloned());
    }
    // imports of the module that did not resolve (a macro import stays open by design: macros
    // resolve by name at the call)
    for i in u.prog.open_reportable_imports(i0) {
        let im = &u.prog.imports[i];
        {
            let (l, c) = u.prog.files[im.file as usize].error_line_col(im.pos);
            errs.push(format!("{}:{}:{}: unresolved import -- name a crate the module depends on", u.prog.file_paths[im.file as usize], l, c));
        }
    }
    if let Some(id) = domain {
        // Observe cancellation between loading and collection, but finish collecting what is
        // already in the shared program. Leaving half-published crates would corrupt later
        // starts and concurrent lazy compilation. The caller records them, then stops.
        let _ = crate::domain::compile_phase(id, "collect");
    }
    if errs.is_empty() || tolerant {
        let _fw = jit::front_write();
        // collect_added also drains diagnostics queued by background checks of the host.
        // As for resolve_imports above, only errors in this module's files refuse its load.
        errs.extend(u.tcx.collect_added(&u.prog, &defs, true).into_iter().filter(|e| mine.iter().any(|p| e.starts_with(p.as_str()))));
        u.publish_owner_verdicts();
    }
    marks.push(("collect", std::time::Instant::now()));
    if tr {
        let mut line = format!("relax module: {} crate(s) front:", new.len());
        for w in marks.windows(2) {
            line.push_str(&format!(" {} {:.2}", w[1].0, (w[1].1 - w[0].1).as_secs_f64() * 1e3));
        }
        eprintln!("{} ms ({} defs)", line, u.prog.defs.len() - d0);
    }
    Ok(Added { crates, defs, d0, e0, f0, errs })
}

/// Parses, resolves, collects and type-checks a crate loaded at run time (on the owner thread);
/// `sandbox`: the compile-time refusal applies. On an error nothing of it stays reachable.
unsafe fn front(up: *mut Unit, name: &str, path: &str, deps: &[String], sandbox: bool) -> Result<(u32, u32, Vec<DefId>), Vec<String>> {
    let session = unsafe { crate::jit::unit_session(up) };
    let sess = &session;
    let u = &mut *up;
    let mut dep_list = Vec::new();
    // std, then the named crates of the running program (the newest crate of each name)
    for c in ["core", "alloc", "std"].iter().map(|s| s.to_string()).chain(deps.iter().cloned()) {
        let found = (0..u.prog.crates.len()).rev().find(|&k| u.prog.syms.str(u.prog.crates[k].name) == c.replace('-', "_"));
        match found {
            Some(k) => dep_list.push((u.prog.syms.str(u.prog.crates[k].name).to_string(), Dep::Existing(k as u32))),
            None if matches!(c.as_str(), "core" | "alloc" | "std") => {}
            None => return Err(vec![format!("{}: dependency `{}` is not a crate of the running program", path, c)]),
        }
    }
    let cfg = crate::program_cfg(sess, &[]);
    let tr = module_trace();
    let mut marks: Vec<(&str, std::time::Instant)> = vec![("", std::time::Instant::now())];
    // the crates this load adds are a sandboxed module's from here on: an initializer of theirs
    // the front end evaluates (a type's array length, a discriminant) is checked first
    let _checking = sandbox.then(|| CheckingFront::begin((*up).prog.crates.len() as u32));
    let added = match add_crates(up, &[NewCrate { name: crate::crates::own_crate_name(name.to_string()), path: path.to_string(), edition: 2021, cfg, deps: dep_list, proc_macro: false }], false, None) {
        Ok(a) => a,
        Err(e) => return Err(if _checking.is_some() { CheckingFront::lead(e) } else { e }),
    };
    let u = &mut *up;
    let Added { crates, defs, d0, e0, f0, mut errs } = added;
    let krate = crates[0];
    if errs.is_empty() {
        errs.extend(check_orphans(u, krate, &defs));
    }
    // the refusal's syntax half before any body is type-checked (a type check can evaluate)
    if errs.is_empty() && sandbox {
        errs.extend(sandbox_syntax_kept(&u.prog, krate));
    }
    let root_file = (f0 as u32..u.prog.files.len() as u32).find(|&f| u.prog.file_paths[f as usize] == path).unwrap_or(f0 as u32);
    let mut bodies: Vec<crate::typeck::Body> = Vec::new();
    if errs.is_empty() {
        // every fn, const, static and associated const of the module, generic bodies included,
        // type-checks
        for &d in &defs {
            if !matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::Static | DefKind::AssocConst) {
                continue;
            }
            if let Some(a) = owner_identity_args(&u.prog, &u.tcx, d) {
                let b = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::typeck::checked_body(&crate::tcx::EvalCx::new(&u.prog, &u.tcx, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), &crate::tcx::EvalState::new()), &u.prog, &u.tcx, d, &a)));
                match b {
                    Ok(b) => {
                        for e in &b.errors {
                            if !errs.contains(e) {
                                errs.push(e.clone());
                            }
                        }
                        bodies.push(b);
                    }
                    Err(_) => errs.push(format!("internal compiler error type-checking {} -- Relax bug, report it", u.prog.def_path(d))),
                }
            }
        }
    }
    marks.push(("typeck", std::time::Instant::now()));
    if errs.is_empty() && sandbox {
        errs.extend(sandbox_paths(&u.prog, &u.tcx, &bodies.iter().collect::<Vec<_>>()));
    }
    // every const-context body (the items', and the anonymous constants of signatures: array
    // lengths, discriminants, const parameter defaults) passes the const check too, evaluated or not
    if errs.is_empty() && sandbox {
        let anons = crate::borrowck::body::signature_anon_consts(&u.prog, &u.tcx, krate);
        for b in bodies.iter().filter(|b| matches!(u.prog.def(b.def).kind, DefKind::Const | DefKind::Static | DefKind::AssocConst)).map(|b| (b.def, b.args.to_vec())).chain(anons.into_iter().map(|d| (d, Vec::new()))).collect::<Vec<_>>() {
            for e in const_body_refusal(&u.prog, &u.tcx, b.0, &b.1) {
                if !errs.contains(&e) {
                    errs.push(e);
                }
            }
        }
    }
    marks.push(("check", std::time::Instant::now()));
    if tr {
        let mut line = format!("relax module: {} front:", name);
        for w in marks.windows(2) {
            line.push_str(&format!(" {} {:.2}", w[1].0, (w[1].1 - w[0].1).as_secs_f64() * 1e3));
        }
        eprintln!("{} ms ({} defs)", line, u.prog.defs.len() - d0);
    }
    if _checking.is_some() {
        errs = CheckingFront::lead(errs);
    }
    if !errs.is_empty() {
        drop_defs(up, &defs);
        let u = &mut *up;
        let _fw = jit::front_write();
        u.prog.errors.truncate(e0);
        return Err(errs);
    }
    Ok((krate, root_file, defs))
}

/// Takes defs out of the program (a refused load, an unload).
pub(crate) unsafe fn drop_defs(up: *mut Unit, defs: &[DefId]) {
    let _fw = jit::front_write();
    drop_defs_held(up, defs);
}

/// `drop_defs` with the front end's write lock held by the caller.
unsafe fn drop_defs_held(up: *mut Unit, defs: &[DefId]) {
    let u = &mut *up;
    let impls: Vec<DefId> = defs.iter().copied().filter(|d| u.prog.def(*d).kind == DefKind::Impl).collect();
    u.prog.unbind_defs(defs);
    u.tcx.uncollect_impls(&impls);
    u.publish_owner_verdicts();
    u.prog.reclaim_caches();
}

/// Compiles `roots` and everything they reach, then installs it (nothing installs on an error
/// in code `mine` claims).
unsafe fn compile_all(up: *mut Unit, roots: Vec<u32>, mine: &dyn Fn(&Unit, u32) -> bool, own: &dyn Fn(&Unit, u32) -> bool) -> Result<(), Vec<String>> {
    let built = crate::reload::compile_reachable(up, roots, mine, own)?;
    for (id, r) in built {
        match r {
            Ok(c) => {
                jit::install_first(up, id, &c.0, c.1, &c.2);
            }
            Err(e) => {
                jit::install_failed(up, id, &e);
            }
        }
    }
    Ok(())
}

fn root_fns(u: &Unit, defs: &[DefId]) -> Vec<DefId> {
    defs.iter().copied().filter(|d| matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) && u.tcx.fn_sig(&u.prog, *d).map_or(false, |s| s.n_generics == 0)).collect()
}

/// Loads a trusted module (`--allow-host-modules`; on the owner thread): it runs as host code.
unsafe fn load(up: *mut Unit, name: &str, path: &str, deps: &[String], sandbox: bool) -> Result<(u32, u32, Vec<DefId>), Vec<String>> {
    let (krate, root_file, defs) = front(up, name, path, deps, sandbox)?;
    note_module_crate(krate);
    let u = &mut *up;
    let roots: Vec<u32> = root_fns(u, &defs).into_iter().map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect();
    let mine = |u: &Unit, id: u32| match &u.fns[id as usize].key {
        FnKey::Inst(d, _) => u.prog.def(*d).krate == krate,
        FnKey::Closure(file, _, _) => u.prog.file_crate.get(*file as usize) == Some(&krate),
        _ => false,
    };
    if let Err(e) = compile_all(up, roots, &mine, &mine) {
        drop_defs(up, &defs);
        return Err(e);
    }
    Ok((krate, root_file, defs))
}

/// A trusted crate an embedder added to its running unit (`load_trusted_crate`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedModuleHandle {
    /// Its number among the unit's trusted loads (never reused).
    pub handle: u64,
    /// Its crate index.
    pub krate: u32,
    /// Its root fns without generics: the roots an ahead-of-time compile starts from.
    pub root_defs: Vec<DefId>,
}

static TRUSTED_LOADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Runs Relax's compile-time safe-Rust sandbox checks (expanded AST syntax refusal, resolved
/// std-path allow-list, and const-body checks) on crate `krate` of an already-collected
/// `Program`/`Tcx`. Returns one diagnostic per violation (empty means safe-sandbox compliant).
pub fn verify_crate_sandbox(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, krate: u32) -> Vec<String> {
    let mut errs = sandbox_syntax(prog, krate);
    if !errs.is_empty() {
        return errs;
    }
    let defs: Vec<DefId> = (0..prog.defs.len() as u32)
        .map(DefId)
        .filter(|&d| prog.def(d).krate == krate)
        .collect();
    let mut bodies: Vec<crate::typeck::Body> = Vec::new();
    for &d in &defs {
        if !matches!(prog.def(d).kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::Static | DefKind::AssocConst) {
            continue;
        }
        if let Some(a) = owner_identity_args(prog, tcx, d) {
            let b = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::typeck::checked_body(
                    &crate::tcx::EvalCx::new(prog, tcx, crate::tcx::TypingEnv::fully_monomorphized(prog), &crate::tcx::EvalState::new()),
                    prog,
                    tcx,
                    d,
                    &a,
                )
            }));
            match b {
                Ok(b) => {
                    for e in &b.errors {
                        if !errs.contains(e) {
                            errs.push(e.clone());
                        }
                    }
                    bodies.push(b);
                }
                Err(_) => errs.push(format!("internal compiler error type-checking {} -- Relax bug, report it", prog.def_path(d))),
            }
        }
    }
    if errs.is_empty() {
        errs.extend(sandbox_paths(prog, tcx, &bodies.iter().collect::<Vec<_>>()));
    }
    if errs.is_empty() {
        let anons = crate::borrowck::body::signature_anon_consts(prog, tcx, krate);
        for (def, args) in bodies
            .iter()
            .filter(|b| matches!(prog.def(b.def).kind, DefKind::Const | DefKind::Static | DefKind::AssocConst))
            .map(|b| (b.def, b.args.to_vec()))
            .chain(anons.into_iter().map(|d| (d, Vec::new())))
        {
            for e in const_body_refusal(prog, tcx, def, &args) {
                if !errs.contains(&e) {
                    errs.push(e);
                }
            }
        }
    }
    errs
}

/// Adds crate `name` (root file `path`, depending on the running program's crates `deps` besides
/// std) to unit `up` in **safe-Rust sandbox mode**: Relax's compile-time refusal forbids `unsafe`,
/// `extern`, raw pointers, `static mut`, `union`, `asm!`, forbidden attributes, and denied std
/// paths (after macro expansion and name resolution). On any violation nothing stays reachable;
/// on success the caller precompiles its roots at O3 (`jit::precompile_o3_from`).
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn load_sandboxed_driver_crate(up: *mut Unit, name: &str, path: &str, deps: &[String]) -> Result<TrustedModuleHandle, String> {
    let _kept = crate::zone_alloc::kept();
    let r = crate::owner::call(crate::owner::Class::Program, || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(u32, Vec<DefId>), Vec<String>> {
            let (krate, _root_file, defs) = front(up, name, path, deps, true)?;
            note_module_crate(krate);
            let u = &*up;
            Ok((krate, root_fns(u, &defs)))
        }))
    });
    match r {
        Ok(Ok((krate, root_defs))) => Ok(TrustedModuleHandle { handle: TRUSTED_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed), krate, root_defs }),
        Ok(Err(errs)) => Err(errs.join("\n")),
        Err(p) => {
            let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".to_string());
            Err(format!("internal compiler error loading {name}: {msg}{} -- Relax bug, report it", jit::take_ice_location()))
        }
    }
}

/// Adds crate `name` (root file `path`, depending on the running program's crates `deps` besides
/// std) to unit `up` as trusted host code, the way `--allow-host-modules` loads a module: no
/// sandbox, so `unsafe`, raw pointers and the host's functions are allowed. It is parsed,
/// resolved, collected and type-checked (an error refuses it and leaves nothing of it reachable);
/// its code is not built here: the caller compiles its roots (`jit::precompile_o3_from`), and its
/// code goes to the crate's own code group, made unreachable by `unload_trusted_crate`. The
/// sandboxed module loads (`__relax_module_load_src`) are unchanged.
///
/// # Safety
/// `up` is a live unit; called off the owner thread.
pub unsafe fn load_trusted_crate(up: *mut Unit, name: &str, path: &str, deps: &[String]) -> Result<TrustedModuleHandle, String> {
    let _kept = crate::zone_alloc::kept();
    let r = crate::owner::call(crate::owner::Class::Program, || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(u32, Vec<DefId>), Vec<String>> {
            let (krate, _root_file, defs) = front(up, name, path, deps, false)?;
            note_module_crate(krate);
            let u = &*up;
            Ok((krate, root_fns(u, &defs)))
        }))
    });
    match r {
        Ok(Ok((krate, root_defs))) => Ok(TrustedModuleHandle { handle: TRUSTED_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed), krate, root_defs }),
        Ok(Err(errs)) => Err(errs.join("\n")),
        Err(p) => {
            let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".to_string());
            Err(format!("internal compiler error loading {name}: {msg}{} -- Relax bug, report it", jit::take_ice_location()))
        }
    }
}

/// Takes the trusted crate of `handle` out of unit `up`: its code never runs again (a stored fn
/// pointer, a return into it, a frame still in it is a stale access: invalid.rs) and its
/// definitions leave the program. Nothing else's code is touched.
///
/// # Safety
/// `up` is a live unit; called off the owner thread, with no thread in the crate's code.
pub unsafe fn unload_trusted_crate(up: *mut Unit, handle: TrustedModuleHandle) {
    let _kept = crate::zone_alloc::kept();
    let krate = handle.krate;
    crate::owner::call(crate::owner::Class::Program, || {
        let u = &mut *up;
        let name = u.prog.syms.str(u.prog.crates[krate as usize].name).to_string();
        crate::invalid::invalidate(
            u,
            |g| matches!(g, crate::invalid::Group::Module { krate: k, .. } if k == krate),
            0,
            "unloaded module",
            Some(&name),
            &format!("unload of trusted crate `{}`: its code never runs again", name),
        );
        let mut defs: Vec<DefId> = (0..u.prog.defs.len()).filter(|&i| u.prog.defs[i].krate == krate).map(|i| DefId(i as u32)).collect();
        defs.extend(handle.root_defs.iter().copied());
        defs.sort_unstable_by_key(|d| d.0);
        defs.dedup();
        let _fw = jit::front_write();
        drop_defs_held(up, &defs);
    });
}

/// Why `load_in_module` loaded nothing.
pub(crate) enum InModuleErr {
    /// the front end is read now (type checks, lowering off the owner): nothing was changed, and
    /// the owner did not wait for it -- the requester asks again (inspect::owner_loading)
    FrontBusy,
    /// the module's errors (nothing of it stays reachable)
    Errors(Vec<String>),
}

/// makepad inspect's probes and `eval`: compiles `v` as a new private child module `name` of
/// module `parent` (Program::add_child_module: the parent's private items, imports and `crate::`
/// paths are in scope), type-checks it and compiles its non-generic fns and what they reach
/// (owner thread): (the child module, its definitions). On an error nothing of it stays reachable.
/// The owner never waits for the front end here (inspect never holds the owner behind a
/// reader: the program's own requests queue behind it): the program change takes the front
/// end's write lock only if it is free now, else FrontBusy; a refused module's removal that finds
/// it busy is queued as owner work.
pub(crate) unsafe fn load_in_module(up: *mut Unit, parent: u32, name: &str, v: crate::program::FileVersion) -> Result<(u32, Vec<DefId>), InModuleErr> {
    let u = &mut *up;
    let d0 = u.prog.defs.len();
    let i0 = u.prog.imports.len();
    let e0 = u.prog.errors.len();
    let f0 = u.prog.files.len();
    let path = v.path.clone();
    let Some(fw) = jit::front_try_write() else { return Err(InModuleErr::FrontBusy) };
    let child = {
        crate::run::preserve_collected_boot(u);
        u.tcx.collect_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        u.publish_owner_verdicts();
        let r = u.prog.add_child_module(parent, name, v);
        if r.is_ok() {
            u.prog.resolve_imports_added(i0, d0);
        }
        u.prog.reclaim_caches();
        r
    };
    let defs: Vec<DefId> = (d0 as u32..u.prog.defs.len() as u32).map(DefId).collect();
    // (the front write is held across the failure's removal when it fails at once)
    let mut fw = Some(fw);
    let fail = |up: *mut Unit, fw: Option<std::sync::RwLockWriteGuard<'static, ()>>, errs: Vec<String>| -> Result<(u32, Vec<DefId>), InModuleErr> {
        match fw.or_else(jit::front_try_write) {
            Some(g) => {
                drop_defs_held(up, &defs);
                (&mut *up).prog.errors.truncate(e0);
                drop(g);
            }
            None => {
                // a reader holds the front end now: the removal is the owner's next work of its
                // own (the module is private and nothing calls into it meanwhile)
                let (defs, path, upn) = (defs.clone(), path.clone(), up as usize);
                crate::owner::post_queued(crate::owner::Class::Program, move || {
                    let up = upn as *mut Unit;
                    let _g = jit::front_write();
                    drop_defs_held(up, &defs);
                    (&mut *up).prog.errors.retain(|e| !e.starts_with(path.as_str()));
                });
            }
        }
        Err(InModuleErr::Errors(errs))
    };
    let (child, _file) = match child {
        Ok(c) => c,
        Err(e) => return fail(up, fw.take(), vec![e]),
    };
    let u = &mut *up;
    let mine_file = |p: &str| p == path;
    let mut errs: Vec<String> = u.prog.errors[e0..].iter().filter(|e| e.starts_with(path.as_str())).cloned().collect();
    for im in u.prog.imports.iter().skip(i0) {
        if !im.done {
            let (l, c) = u.prog.files[im.file as usize].error_line_col(im.pos);
            errs.push(format!("{}:{}:{}: unresolved import", u.prog.file_paths[im.file as usize], l, c));
        }
    }
    if errs.is_empty() {
        // (still under the add's front write) collected as a load is (Tcx::collect_loaded): the
        // child module is new and private under a fresh name, so it changes no existing item --
        // the visible crates' declarations and solver answers stay. (As a collection of added
        // items it dropped every declaration of every crate that sees the module: an eval or
        // `static` in a base crate like makepad_platform re-derived the whole program's
        // signatures, and a cold start under a loop of them did not reach its present.)
        let visible = u.prog.crates_seeing_files(f0 as u32..u.prog.files.len() as u32);
        errs.extend(u.tcx.collect_loaded(&u.prog, &defs, &visible).into_iter().filter(|e| e.starts_with(path.as_str())));
        u.publish_owner_verdicts();
    }
    if !errs.is_empty() {
        return fail(up, fw.take(), errs);
    }
    drop(fw.take());
    if errs.is_empty() {
        for &d in &defs {
            if !matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::Static | DefKind::AssocConst) {
                continue;
            }
            if let Some(a) = crate::borrowck::identity_args(&u.tcx, &u.prog, d) {
                let b = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::typeck::checked_body(&crate::tcx::EvalCx::new(&u.prog, &u.tcx, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), &crate::tcx::EvalState::new()), &u.prog, &u.tcx, d, &a)));
                match b {
                    Ok(b) => {
                        for e in &b.errors {
                            if !errs.contains(e) {
                                errs.push(e.clone());
                            }
                        }
                    }
                    Err(_) => errs.push(format!("internal compiler error type-checking {} -- Relax bug, report it", u.prog.def_path(d))),
                }
            }
        }
    }
    if !errs.is_empty() {
        return fail(up, None, errs);
    }
    let roots: Vec<u32> = root_fns(u, &defs).into_iter().map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect();
    let mine = |u: &Unit, id: u32| match &u.fns[id as usize].key {
        FnKey::Inst(d, _) => mine_file(&u.prog.file_paths[u.prog.def(*d).file as usize]),
        FnKey::Closure(file, _, _) => u.prog.file_paths.get(*file as usize).is_some_and(|p| mine_file(p)),
        _ => false,
    };
    if let Err(e) = compile_all(up, roots, &mine, &mine) {
        return fail(up, None, e);
    }
    Ok((child, defs))
}

/// The module a `crate::a::b` / `krate::a::b` path names (a crate's root for `krate`): inspect's
/// `--in` and the scope of a hooked fn.
pub(crate) fn module_named(u: &Unit, path: &str) -> Option<u32> {
    let path = path.trim().trim_start_matches("::");
    let mut segs = path.split("::").filter(|s| !s.is_empty());
    let first = segs.next()?.replace('-', "_");
    let krate = (0..u.prog.crates.len()).rev().find(|&k| u.prog.syms.str(u.prog.crates[k].name) == first)?;
    let mut m = u.prog.crates[krate].root_mod;
    for s in segs {
        let sym = u.prog.syms.get(s)?;
        let d = *u.prog.mods[m as usize].types.get(&sym)?;
        if u.prog.def(d).kind != DefKind::Mod {
            return None;
        }
        m = u.prog.def(d).sub;
    }
    Some(m)
}

/// The module whose scope resolves the names in fn `d`'s body (its block module's named module).
pub(crate) fn scope_of(u: &Unit, d: DefId) -> u32 {
    u.prog.mods[u.prog.def(d).scope as usize].normal
}

/// How an export's parameter or result crosses into the sandbox (wrapper generation).
enum Pass {
    /// a scalar, as is
    Plain(String),
    /// `&T` / `&mut T` of a plain-data type: copied into the arena (and back for &mut)
    Copy(String, bool),
    /// `&[T]` / `&mut [T]` of plain data
    Slice(String, bool),
    Str,
    /// `&M` / `&mut M` of a module type: the host holds it as std::relax::Inst
    Inst(String, bool),
}

fn is_scalar(u: &Unit, t: crate::types::TyId) -> bool {
    matches!(u.tcx.tys.kind(t), TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_))
}

fn ty_src(u: &Unit, t: crate::types::TyId) -> String {
    crate::typeck::type_name(&u.prog, &u.tcx, t)
}

/// Whether type `t` names a type of crate `krate` (an impl's self type: a key no cached answer
/// of the rest of the program can hold).
fn mentions_crate(u: &Unit, t: crate::types::TyId, krate: u32, depth: u32) -> bool {
    if depth > 16 {
        return false;
    }
    match u.tcx.tys.kind(t).clone() {
        TyKind::Adt(d, args, _) => u.prog.def(d).krate == krate || u.tcx.tys.list(args).iter().any(|a| mentions_crate(u, *a, krate, depth + 1)),
        TyKind::Dyn(d, args, _, _, _, _, _) => u.prog.def(d).krate == krate || u.tcx.tys.list(args).iter().any(|a| mentions_crate(u, *a, krate, depth + 1)),
        TyKind::Ref(_, x, _) | TyKind::Ptr(_, x) | TyKind::Slice(x) | TyKind::Array(x, _) => mentions_crate(u, x, krate, depth + 1),
        TyKind::Tuple(v) => u.tcx.tys.list(v).iter().any(|a| mentions_crate(u, *a, krate, depth + 1)),
        _ => false,
    }
}

/// New module impls may not alter trait/method answers for the host's types.
/// Used by cold loads and by reload before publishing newly streamed definitions.
pub(crate) fn check_orphans(u: &Unit, krate: u32, defs: &[DefId]) -> Vec<String> {
    let mut errs = Vec::new();
    for &d in defs {
        if u.prog.def(d).krate != krate || u.prog.def(d).kind != DefKind::Impl { continue; }
        let Some(st) = u.tcx.impl_self(&u.prog, d) else { continue };
        let trait_local = u.tcx.impl_trait(&u.prog, d).map(|td| u.prog.def(td).krate == krate);
        if trait_local != Some(true) && !mentions_crate(u, st, krate, 0) {
            let def = u.prog.def(d);
            let pf = &u.prog.files[def.file as usize];
            let (line, col) = pf.line_col(pf.ast.item(def.item).lo);
            errs.push(format!(
                "{}:{}:{}: impl for `{}`: a module may implement only its own traits, or traits for its own types (the orphan rule)",
                u.prog.file_paths[def.file as usize], line, col, crate::typeck::type_name(&u.prog, &u.tcx, st)
            ));
        }
    }
    errs
}

/// Plain data: bytes that mean the same at any address (no pointers, references, boxes or fn
/// pointers anywhere inside): copied bitwise into a module's arena.
fn plain_data(u: &Unit, t: crate::types::TyId) -> bool {
    plain_data_d(u, t, 0)
}

fn plain_data_d(u: &Unit, t: crate::types::TyId, depth: u32) -> bool {
    if depth > 16 {
        return false;
    }
    match u.tcx.tys.kind(t).clone() {
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) => true,
        TyKind::Array(e, _) => plain_data_d(u, e, depth + 1),
        TyKind::Tuple(v) => u.tcx.tys.list(v).iter().all(|x| plain_data_d(u, *x, depth + 1)),
        TyKind::Adt(d, args, _) => match u.tcx.adts.get(&d) {
            Some(a) if !a.is_union => a.variants.iter().enumerate().all(|(vi, v)| (0..v.fields.len()).all(|fi| plain_data_d(u, u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, vi as u32, fi as u32, u.tcx.tys.list(args)), depth + 1))),
            _ => false,
        },
        _ => false,
    }
}

/// Results must also be Copy and name only host types, including in generic arguments and
/// nested fields. A dependency can itself be a run-time module: its types cannot escape either.
pub(crate) fn plain_result(u: &Unit, t: crate::types::TyId) -> bool {
    fn host_types(u: &Unit, t: crate::types::TyId, depth: u32) -> bool {
        if depth > 16 { return false; }
        match u.tcx.tys.kind(t).clone() {
            TyKind::Adt(d, args, _) => {
                !crate::sandbox::is_sandboxed_crate_key(&u.sandbox, &u.prog, &FnKey::Inst(d, Vec::new()))
                    && u.tcx.tys.list(args).iter().all(|a| host_types(u, *a, depth + 1))
                    && u.tcx.adts.get(&d).map_or(false, |a| a.variants.iter().enumerate().all(|(vi, v)| (0..v.fields.len()).all(|fi| host_types(u, u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, vi as u32, fi as u32, u.tcx.tys.list(args)), depth + 1))))
            }
            TyKind::Array(e, _) => host_types(u, e, depth + 1),
            TyKind::Tuple(v) => u.tcx.tys.list(v).iter().all(|x| host_types(u, *x, depth + 1)),
            _ => is_scalar(u, t),
        }
    }
    plain_data(u, t) && u.is_copy(t) && host_types(u, t, 0)
}

fn named_type(u: &Unit, t: crate::types::TyId, path: &str) -> bool {
    matches!(u.tcx.tys.kind(t), TyKind::Adt(d, _, _) if u.prog.def_path(*d) == path)
}

pub(crate) fn boundary_result(u: &Unit, t: crate::types::TyId) -> bool {
    plain_result(u, t) || string_result(u, t) != 0
}

fn string_result(u: &Unit, t: crate::types::TyId) -> u8 {
    if named_type(u, t, "core::string::String") { return 1; }
    if let TyKind::Adt(d, args, _) = u.tcx.tys.kind(t) {
        if u.prog.def_path(*d) == "core::result::Result" && u.tcx.tys.list(*args).len() == 2
            && plain_result(u, u.tcx.tys.list(*args)[0]) && named_type(u, u.tcx.tys.list(*args)[1], "core::string::String") { return 2; }
    }
    0
}

fn classify_param(u: &Unit, krate: u32, t: crate::types::TyId) -> Option<Pass> {
    if is_scalar(u, t) || named_type(u, t, "std::relax::Host") {
        return Some(Pass::Plain(ty_src(u, t)));
    }
    match u.tcx.tys.kind(t).clone() {
        TyKind::Ref(mutbl, inner, _) => match u.tcx.tys.kind(inner).clone() {
            TyKind::Str if !mutbl => Some(Pass::Str),
            TyKind::Slice(e) if plain_data(u, e) => Some(Pass::Slice(ty_src(u, e), mutbl)),
            TyKind::Adt(d, _, _) if u.prog.def(d).krate == krate => Some(Pass::Inst(ty_src(u, inner), mutbl)),
            _ if plain_data(u, inner) => Some(Pass::Copy(ty_src(u, inner), mutbl)),
            _ => None,
        },
        _ => None,
    }
}

/// The host wrapper crate of a sandboxed module: one fn per supported export.
fn wrapper_source(u: &Unit, krate: u32, modname: &str, idx: u32, defs: &[DefId]) -> (String, Vec<String>) {
    let mut src = String::from("#![allow(unused)]\n// generated by Relax: host wrappers of a sandboxed module (modules.rs)\n");
    let mut skipped = Vec::new();
    let root = u.prog.crates[krate as usize].root_mod;
    for d in root_fns(u, defs) {
        let def = u.prog.def(d);
        if def.kind != DefKind::Fn || !def.is_pub || def.scope != root {
            continue;
        }
        let fname = u.prog.syms.str(def.name).to_string();
        let sig = match u.tcx.fn_sig(&u.prog, d) {
            Some(s) => s,
            None => continue,
        };
        let mut params = Vec::new();
        let mut pre = String::new();
        let mut args = Vec::new();
        let mut post = String::new();
        let mut ok = true;
        for (k, &t) in sig.params(&u.tcx.tys).iter().enumerate() {
            let a = format!("a{}", k);
            match classify_param(u, krate, t) {
                Some(Pass::Plain(ts)) => {
                    params.push(format!("{}: {}", a, ts));
                    args.push(a);
                }
                Some(Pass::Copy(ts, false)) => {
                    params.push(format!("{}: &{}", a, ts));
                    pre.push_str(&format!("    let {a}s = std::relax::__sb_in({a});\n"));
                    args.push(format!("{}s", a));
                }
                Some(Pass::Copy(ts, true)) => {
                    params.push(format!("{}: &mut {}", a, ts));
                    pre.push_str(&format!("    let {a}s = std::relax::__sb_in_mut(&*{a});\n"));
                    args.push(format!("&mut *{}s", a));
                    post.push_str(&format!("    std::relax::__sb_out({a}, &*{a}s);\n"));
                }
                Some(Pass::Slice(ts, false)) => {
                    params.push(format!("{}: &[{}]", a, ts));
                    pre.push_str(&format!("    let {a}s = std::relax::__sb_in_slice({a});\n"));
                    args.push(format!("{}s", a));
                }
                Some(Pass::Slice(ts, true)) => {
                    params.push(format!("{}: &mut [{}]", a, ts));
                    pre.push_str(&format!("    let {a}s = std::relax::__sb_in_slice_mut(&*{a});\n"));
                    args.push(format!("&mut *{}s", a));
                    post.push_str(&format!("    std::relax::__sb_out_slice({a}, &*{a}s);\n"));
                }
                Some(Pass::Str) => {
                    params.push(format!("{}: &str", a));
                    pre.push_str(&format!("    let {a}s = std::relax::__sb_in_str({a});\n"));
                    args.push(format!("{}s", a));
                }
                Some(Pass::Inst(ts, mutbl)) => {
                    params.push(format!("{}: std::relax::Inst", a));
                    args.push(format!("unsafe {{ {}.__get{}::<{}>({}) }}", a, if mutbl { "_mut" } else { "" }, ts, idx));
                }
                None => {
                    ok = false;
                    skipped.push(format!("`{}`: parameter {} of type `{}` cannot cross into a sandboxed module (use scalars, references to plain data, slices, &str, or the module's own types)", fname, k + 1, ty_src(u, t)));
                }
            }
        }
        let rt = sig.ret;
        let (ret_src, wrap_ret) = if matches!(u.tcx.tys.kind(rt), TyKind::Tuple(v) if v.is_empty()) {
            ("()".to_string(), "__r".to_string())
        } else if string_result(u, rt) != 0 {
            let wrap = if string_result(u, rt) == 1 { "std::relax::__sb_string(__r)" }
                else { "match __r { Ok(v) => Ok(v), Err(s) => Err(std::relax::__sb_string(s)) }" };
            (ty_src(u, rt), wrap.to_string())
        } else if plain_result(u, rt) {
            // lower::emit_call puts aggregate result storage in the arena before calling
            // the twin, then copies it to this host local before __g restores the frame.
            (ty_src(u, rt), "__r".to_string())
        } else {
            let n = ty_src(u, rt);
            let boxed = match u.tcx.tys.kind(rt) {
                // (a Box in the global allocator: the host frees it as one)
                TyKind::Adt(d, a, _) if u.tcx.adts.get(d).is_some_and(|adt| adt.is_box()) && !a.is_empty() && u.tcx.tys.list(*a)[1..].iter().all(|x| crate::provided::is_global_alloc(&u.tcx, *x)) => match u.tcx.tys.kind(u.tcx.tys.list(*a)[0]) {
                    TyKind::Adt(d, _, _) => u.prog.def(*d).krate == krate,
                    _ => false,
                },
                _ => false,
            };
            if boxed {
                ("std::relax::Inst".to_string(), format!("std::relax::Inst::__from_box({}, __r)", idx))
            } else {
                ok = false;
                skipped.push(format!("`{}`: its result type `{}` cannot leave a sandboxed module (use scalars, (), plain-data arrays/tuples, Copy host structs/enums without pointers/references/Box, or Box of the module's own type)", fname, n));
                (String::new(), String::new())
            }
        };
        if !ok {
            continue;
        }
        src.push_str(&format!(
            "pub fn {f}({ps}) -> {rs} {{\n    let __g = std::relax::__sb_enter({idx});\n{pre}    let __r = {m}::{f}({args});\n{post}    {wr}\n}}\n",
            f = fname,
            ps = params.join(", "),
            rs = ret_src,
            idx = idx,
            pre = pre,
            m = modname,
            args = args.join(", "),
            post = post,
            wr = wrap_ret
        ));
    }
    (src, skipped)
}

/// Publish complete source under its digest. Concurrent writers of the same name
/// supply identical bytes; a reader that already opened the file keeps its copy.
fn stage_module_source(source: &[u8]) -> Result<std::path::PathBuf, String> {
    let dir = crate::dirs::modules_dir();
    crate::pack::ensure_private_dir(&dir)?;
    let name = format!("{}.rs", relax_base::sha256::sha256_hex(source));
    let path = dir.join(&name);
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == source.len() as u64)
        && std::fs::read(&path).is_ok_and(|stored| stored == source)
    {
        return Ok(path);
    }
    crate::pack::write_atomic(&dir, &name, source).map_err(|e| format!("{}: {e}", path.display()))
}

/// Loads a sandboxed module (on the owner thread): its code runs only as twins in its own arena;
/// the host calls it through a generated wrapper crate. Ok: (module crate, root file, its
/// defs and the wrapper's, wrapper crate, arena, unsupported exports).
#[allow(clippy::type_complexity)]
unsafe fn load_sandboxed(up: *mut Unit, idx: u32, name: &str, path: &str, deps: &[String]) -> Result<(u32, u32, Vec<DefId>, u32, std::sync::Arc<crate::sandbox::Arena>, Vec<String>), Vec<String>> {
    let session = unsafe { crate::jit::unit_session(up) };
    let sess = &session;
    let runtime = &sess.runtime;
    let options = &sess.options;
    // --allow-unchecked-modules (tests of the memory confinement alone): no compile-time refusal
    let check = !options.sandbox_nocheck;
    let t0 = std::time::Instant::now();
    let (krate, root_file, mut defs) = front(up, name, path, deps, check)?;
    note_module_crate(krate);
    let t_front = t0.elapsed();
    let fail = |up: *mut Unit, defs: &[DefId], e: Vec<String>| -> Vec<String> {
        drop_defs(up, defs);
        e
    };
    if let Err(e) = crate::sandbox::add_sandboxed_crate(up, krate) {
        return Err(fail(up, &defs, vec![e]));
    }
    let mem: u64 = runtime.module_mem_mb << 20;
    let fuel: i64 = runtime.module_fuel;
    let arena = match crate::sandbox::new_arena(up, idx, name, mem, fuel) {
        Ok(a) => a,
        Err(e) => return Err(fail(up, &defs, vec![e])),
    };
    let (src, skipped) = wrapper_source(&*up, krate, name, idx, &defs);
    let wpath = stage_module_source(src.as_bytes()).map_err(|e| {
        crate::sandbox::free_arena(&*up, &arena);
        fail(up, &defs, vec![format!("cannot write the module wrapper: {}", e)])
    })?;
    let wname = format!("__sbw_{}_{}", name, idx);
    let mut wdeps: Vec<String> = vec![name.to_string()];
    wdeps.extend(deps.iter().cloned());
    let t1 = std::time::Instant::now();
    let (wk, _, wdefs) = match front(up, &wname, &wpath.to_string_lossy(), &wdeps, false) {
        Ok(x) => x,
        Err(e) => {
            crate::sandbox::free_arena(&*up, &arena);
            let mut e = e;
            e.insert(0, format!("{}: the generated wrapper did not compile (Relax bug, report it):", path));
            return Err(fail(up, &defs, e));
        }
    };
    crate::sandbox::add_wrapper_crate(&*up, wk);
    let t_wrap = t1.elapsed();
    let t2 = std::time::Instant::now();
    let u = &mut *up;
    let roots: Vec<u32> = root_fns(u, &wdefs).into_iter().map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect();
    let fns0 = u.fns.len();
    let cached0 = jit::CACHE_AHEAD.load(std::sync::atomic::Ordering::Relaxed);
    if let Err(e) = compile_all(up, roots, &|_, _| true, &|u, id| crate::reload::module_own(u, id)) {
        drop_defs(up, &wdefs);
        crate::sandbox::free_arena(&*up, &arena);
        return Err(fail(up, &defs, e));
    }
    let cached = jit::CACHE_AHEAD.load(std::sync::atomic::Ordering::Relaxed) - cached0;
    // RELAX_MODULE_TRACE=1: where a load's time goes
    if module_trace() {
        eprintln!(
            "relax module: {} loaded in {:.2} ms: front {:.2} (parse, resolve, typeck, check), wrapper {:.2}, compile {:.2} ({} slots, {} linked from the disk cache)",
            name,
            t0.elapsed().as_secs_f64() * 1e3,
            t_front.as_secs_f64() * 1e3,
            t_wrap.as_secs_f64() * 1e3,
            t2.elapsed().as_secs_f64() * 1e3,
            (*up).fns.len() - fns0,
            cached
        );
    }
    defs.extend(wdefs);
    Ok((krate, root_file, defs, wk, arena, skipped))
}

/// The export `name` of a module: a non-generic fn at its root, with its fn-pointer type as
/// `core::any::type_name` prints it.
fn export(u: &mut Unit, m: &Module, name: &str) -> Result<(DefId, String), String> {
    if m.wrapper.is_some() {
        if let Some(why) = m.skipped.iter().find(|w| w.starts_with(&format!("`{}`:", name))) {
            return Err(format!("export {} (module `{}`)", why, m.name));
        }
    }
    let wrapper = m.extra_exports.iter().find(|(n, _)| n == name).map(|(_, k)| *k).or(m.wrapper);
    let root = u.prog.crates[wrapper.unwrap_or(m.krate) as usize].root_mod;
    let sym = u.prog.syms.get(name).ok_or_else(|| format!("module `{}` has no export `{}`", m.name, name))?;
    let d = *u.prog.mods[root as usize].values.get(&sym).ok_or_else(|| format!("module `{}` has no export `{}`", m.name, name))?;
    if u.prog.def(d).kind != DefKind::Fn {
        return Err(format!("`{}` of module `{}` is not a fn", name, m.name));
    }
    let sig = u.tcx.fn_sig(&u.prog, d).ok_or_else(|| format!("`{}` of module `{}` has no signature", name, m.name))?;
    if sig.n_generics != 0 {
        return Err(format!("`{}` of module `{}` is generic: exports are concrete fns", name, m.name));
    }
    let t = u.tcx.tys.intern(TyKind::FnPtr(sig.params, sig.ret, sig.header, 0));
    Ok((d, crate::typeck::type_name(&u.prog, &u.tcx, t)))
}

/// A newly streamed export gets the same generated sandbox wrapper as a cold-loaded one.
/// Existing wrappers and their addresses stay intact. Unit and module locks are held.
unsafe fn ensure_export(up: *mut Unit, idx: usize, m: &mut Module, name: &str) -> Result<(), String> {
    let Some(wk) = m.wrapper else { return Ok(()) };
    let u = &*up;
    let Some(sym) = u.prog.syms.get(name) else { return Ok(()) };
    let root = u.prog.crates[wk as usize].root_mod;
    if u.prog.mods[root as usize].values.contains_key(&sym) || m.extra_exports.iter().any(|(n, _)| n == name) {
        return Ok(());
    }
    let root = u.prog.crates[m.krate as usize].root_mod;
    let Some(&d) = u.prog.mods[root as usize].values.get(&sym) else { return Ok(()) };
    let (src, skipped) = wrapper_source(u, m.krate, &m.name, idx as u32, &[d]);
    if !skipped.is_empty() { return Err(skipped.join("\n")); }
    let wname = format!("__sbw_{}_{}_extra{}", m.name, idx, m.extra_exports.len());
    let path = stage_module_source(src.as_bytes()).map_err(|e| format!("cannot write module wrapper: {}", e))?;
    let mut deps = vec![m.name.clone()];
    deps.extend(u.prog.crates[m.krate as usize].deps.iter().map(|(n, _)| u.prog.syms.str(*n).to_string()));
    let (wk, _, defs) = front(up, &wname, &path.to_string_lossy(), &deps, false).map_err(|e| e.join("\n"))?;
    crate::sandbox::add_wrapper_crate(&*up, wk);
    let u = &mut *up;
    let roots = root_fns(u, &defs).into_iter().map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect();
    if let Err(e) = compile_all(up, roots, &|_, _| true, &|u, id| crate::reload::module_own(u, id)) {
        drop_defs(up, &defs);
        return Err(e.join("\n"));
    }
    m.defs.extend(defs);
    m.extra_exports.push((name.to_string(), wk));
    Ok(())
}

/// Streaming resolves the file by its handle, including from the live watcher.
pub(crate) fn stream_target(h: u64) -> Option<(u32, String)> {
    let ms = MODULES.lock().unwrap_or_else(|e| e.into_inner());
    unhandle(h).and_then(|(i, g)| ms.get(i).filter(|m| m.gen == g && m.alive).map(|m| (m.file, m.path.clone())))
}

pub(crate) fn stream_applied(h: u64, file: u32) {
    let mut ms = MODULES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = unhandle(h).and_then(|(i, g)| ms.get_mut(i).filter(|m| m.gen == g && m.alive)) { m.file = file; }
}

pub extern "C" fn __relax_module_load_stream(name: *const u8, nlen: usize, path: *const u8, plen: usize, src: *const u8, slen: usize, deps: *const u8, dlen: usize) -> u64 {
    let _kept = crate::zone_alloc::kept();
    let up = jit::current_unit();
    if up.is_null() { set_error("no running unit".to_string()); return 0; }
    let session = unsafe { crate::jit::unit_session(up) };
    let sess = &session;
    let path_text = unsafe { String::from_utf8_lossy(bytes(path, plen)) };
    let text = crate::reload::complete_prefix(sess, &path_text, unsafe { bytes(src, slen) }, 2021);
    __relax_module_load_src(name, nlen, path, plen, text.as_ptr(), text.len(), deps, dlen)
}

/// 0 applied, 1 incomplete, 2 needs reload, 3 pending, 4 invalid handle.
pub extern "C" fn __relax_module_stream(h: u64, src: *const u8, slen: usize, kept: *mut usize) -> u32 {
    let _kept = crate::zone_alloc::kept();
    if stream_target(h).is_none() {
        set_error("the module was unloaded".to_string());
        return 4;
    }
    let up = jit::current_unit();
    let o = unsafe { crate::reload::apply_module_stream(up, h, bytes(src, slen).to_vec()) };
    if !kept.is_null() { unsafe { *kept = o.kept; } }
    if o.pending { return 3; }
    match o.rung {
        crate::reload::Rung::Restart => 2,
        crate::reload::Rung::Refuse => 1,
        crate::reload::Rung::Patch if o.group == 0 => 1,
        crate::reload::Rung::Patch => 0,
    }
}

/// std::relax Module::stream_settled: 0 when the live watcher has nothing left of the module's
/// stream, 1 when nothing would settle it (the reason: __relax_module_error).
pub extern "C" fn __relax_module_stream_settled(h: u64) -> u32 {
    let _kept = crate::zone_alloc::kept();
    let up = jit::current_unit();
    if up.is_null() {
        set_error("no running unit".to_string());
        return 1;
    }
    match crate::reload::module_stream_settled(up, h) {
        Ok(()) => 0,
        Err(e) => {
            set_error(e);
            1
        }
    }
}

/// std::relax Module::hold_stream (`on` 1) and its release (`on` 0): 0, or 1 when the module is
/// not loaded (the reason: __relax_module_error).
pub extern "C" fn __relax_module_stream_hold(h: u64, on: u32) -> u32 {
    let _kept = crate::zone_alloc::kept();
    let up = jit::current_unit();
    if up.is_null() {
        set_error("no running unit".to_string());
        return 1;
    }
    if crate::reload::hold_module_stream(up, h, on != 0) { 0 } else {
        set_error("the module was unloaded".to_string());
        1
    }
}

// ------------------------------------------------------------ the program's entries (std::relax)

/// Loads the module at `path` as crate `name`, depending on the running program's crates
/// `deps` (newline-separated names). Returns its handle, or 0 (the errors: __relax_module_error).
pub extern "C" fn __relax_module_load(name: *const u8, nlen: usize, path: *const u8, plen: usize, deps: *const u8, dlen: usize) -> u64 {
    __relax_module_load_src(name, nlen, path, plen, std::ptr::null(), usize::MAX, deps, dlen)
}

/// As __relax_module_load, from source text (`slen` != usize::MAX): `path` then only names the
/// module in errors and positions (embedded presets, user and AI edits held in memory).
pub extern "C" fn __relax_module_load_src(name: *const u8, nlen: usize, path: *const u8, plen: usize, src: *const u8, slen: usize, deps: *const u8, dlen: usize) -> u64 {
    let _kept = crate::zone_alloc::kept();
    // an internal error of Relax's never unwinds into the program (this is an extern "C" entry)
    match std::panic::catch_unwind(|| load_src_inner(name, nlen, path, plen, src, slen, deps, dlen)) {
        Ok(h) => h,
        Err(p) => {
            let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".to_string());
            set_error(format!("internal compiler error loading a module: {}{} -- Relax bug, report it", msg, jit::take_ice_location()));
            0
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn load_src_inner(name: *const u8, nlen: usize, path: *const u8, plen: usize, src: *const u8, slen: usize, deps: *const u8, dlen: usize) -> u64 {
    let (name, mut path, deps) = unsafe {
        (
            String::from_utf8_lossy(bytes(name, nlen)).into_owned(),
            String::from_utf8_lossy(bytes(path, plen)).into_owned(),
            String::from_utf8_lossy(bytes(deps, dlen)).lines().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>(),
        )
    };
    // Staged source keeps the caller's spelling in diagnostics and source positions.
    let shown = path.clone();
    let mut temp: Option<String> = None;
    if slen != usize::MAX {
        path = match stage_module_source(unsafe { bytes(src, slen) }) {
            Ok(file) => file.to_string_lossy().into_owned(),
            Err(e) => {
                set_error(format!("{}: cannot stage the module text: {}", shown, e));
                return 0;
            }
        };
        temp = Some(path.clone());
    }
    let up = jit::current_unit();
    if up.is_null() {
        set_error("no running unit".to_string());
        return 0;
    }
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    // --allow-host-modules: a trusted module (host code, no sandbox; diagnosis only)
    let trusted = options.modules_trusted;
    let fix = |t: String| -> String {
        match &temp {
            Some(tp) => t.replace(tp.as_str(), &shown),
            None => t,
        }
    };
    // the module's index (its handle) before it exists: wrappers name it
    let idx = {
        let mut ms = MODULES.lock().unwrap_or_else(|e| e.into_inner());
        ms.push(Module { name: name.clone(), krate: u32::MAX, file: 0, path: shown.clone(), defs: Vec::new(), gen: 0, alive: false, arena: None, wrapper: None, extra_exports: Vec::new(), skipped: Vec::new() });
        ms.len() - 1
    };
    let r = crate::owner::call(crate::owner::Class::Program, || {
        let r = if trusted {
            unsafe { load(up, &name, &path, &deps, false) }.map(|(k, f, d)| (k, f, d, None, None, Vec::new()))
        } else {
            unsafe { load_sandboxed(up, idx as u32, &name, &path, &deps) }.map(|(k, f, d, w, a, sk)| (k, f, d, Some(w), Some(a), sk))
        };
        if r.is_ok() && temp.is_some() {
            let u = unsafe { &mut *up };
            if let Ok((_, file, _, _, _, _)) = &r {
                u.prog.file_paths[*file as usize] = shown.clone();
            }
        }
        r
    });
    match r {
        Ok((krate, file, defs, wrapper, arena, skipped)) => {
            let mut ms = MODULES.lock().unwrap_or_else(|e| e.into_inner());
            ms[idx] = Module { name, krate, file, path: shown, defs, gen: 1, alive: true, arena, wrapper, extra_exports: Vec::new(), skipped };
            handle(idx, 1)
        }
        Err(e) => {
            set_error(fix(e.join("\n")));
            0
        }
    }
}

/// The callable address of export `name` checked against the fn-pointer type `ty`
/// (type_name); 0 with an error otherwise.
pub extern "C" fn __relax_module_get(h: u64, name: *const u8, nlen: usize, ty: *const u8, tlen: usize) -> u64 {
    let _kept = crate::zone_alloc::kept();
    let (name, ty) = unsafe { (String::from_utf8_lossy(bytes(name, nlen)).into_owned(), String::from_utf8_lossy(bytes(ty, tlen)).into_owned()) };
    let mut ms = MODULES.lock().unwrap_or_else(|e| e.into_inner());
    let (idx, m) = match unhandle(h).and_then(|(i, g)| ms.get_mut(i).filter(|m| m.gen == g && m.alive).map(|m| (i, m))) {
        Some(m) => m,
        None => {
            set_error("the module was unloaded".to_string());
            return 0;
        }
    };
    let up = jit::current_unit();
    let r = crate::owner::call(crate::owner::Class::Program, || {
        let ready = unsafe { ensure_export(up, idx, m, &name) };
        let u = unsafe { &mut *up };
        ready.and_then(|_| export(u, m, &name)).and_then(|(d, t)| {
            if t != ty {
                return Err(format!("export `{}` of module `{}` is `{}`, not `{}`", name, m.name, t, ty));
            }
            let id = u.fn_id(FnKey::Inst(d, Vec::new()));
            Ok(u.entry(id))
        })
    });
    match r {
        Ok(a) => a,
        Err(e) => {
            set_error(e);
            0
        }
    }
}

/// Applies a new text of the module (hot reload: one transaction). 0 applied; 1 refused (errors
/// in __relax_module_error); 2 the edit needs a fresh load (layout or item-set change: unload,
/// then load the new text); 3 unloaded handle.
pub extern "C" fn __relax_module_replace(h: u64, src: *const u8, slen: usize) -> u32 {
    let _kept = crate::zone_alloc::kept();
    let src = unsafe { bytes(src, slen).to_vec() };
    let up = jit::current_unit();
    let Some(o) = (unsafe { crate::reload::finish_module_stream(up, h, src) }) else {
        set_error("the module was unloaded".to_string());
        return 3;
    };
    let error = || o.lines.join("\n");
    match o.rung {
        crate::reload::Rung::Patch => 0,
        crate::reload::Rung::Refuse => {
            set_error(error());
            1
        }
        crate::reload::Rung::Restart => {
            set_error(error());
            2
        }
    }
}

/// Unloads a module: its names leave the program (code stays mapped for frames and stored
/// fn pointers still in it). Later uses of the handle fail.
pub extern "C" fn __relax_module_unload(h: u64) {
    let _kept = crate::zone_alloc::kept();
    crate::reload::forget_module_stream(jit::current_unit(), h);
    let module_crate;
    let module_name;
    let mut defs = {
        let mut ms = MODULES.lock().unwrap_or_else(|e| e.into_inner());
        match unhandle(h).and_then(|(i, g)| ms.get_mut(i).filter(|m| m.gen == g && m.alive)) {
            Some(m) => {
                module_crate = m.krate;
                module_name = m.name.clone();
                m.alive = false;
                m.gen += 1;
                if let Some(a) = m.arena.take() {
                    crate::sandbox::free_arena(unsafe { &*jit::current_unit() }, &a);
                }
                std::mem::take(&mut m.defs)
            }
            None => return,
        }
    };
    let up = jit::current_unit();
    crate::owner::call(crate::owner::Class::Program, || {
        let u = unsafe { &mut *up };
        // its code never runs again (invalid.rs): a stored fn pointer, a return into it, a frame
        // still in it is a stale access
        crate::invalid::invalidate(
            u,
            |g| matches!(g, crate::invalid::Group::Module { krate, .. } if krate == module_crate),
            0,
            "unloaded module",
            Some(&module_name),
            &format!("Module::unload of `{}`: an unloaded module's code never runs again", module_name),
        );
        defs.extend((0..u.prog.defs.len()).filter(|&i| u.prog.defs[i].krate == module_crate).map(|i| DefId(i as u32)));
        defs.sort_unstable_by_key(|d| d.0);
        defs.dedup();
        {
            let _fw = jit::front_write();
            let impls: Vec<DefId> = defs.iter().copied().filter(|d| u.prog.def(*d).kind == DefKind::Impl).collect();
            u.prog.unbind_defs(&defs);
            u.tcx.uncollect_impls(&impls);
            u.publish_owner_verdicts();
            unsafe {
                u.prog.reclaim_caches();
            }
        }
    });
}

/// Copies this thread's last module error into `buf` (up to `cap` bytes); returns its length.
pub extern "C" fn __relax_module_error(buf: *mut u8, cap: usize) -> usize {
    LAST_ERROR.with(|l| {
        let l = l.borrow();
        let n = l.len().min(cap);
        if !buf.is_null() && n > 0 {
            unsafe { std::ptr::copy_nonoverlapping(l.as_ptr(), buf, n) };
        }
        l.len()
    })
}

/// A wrapper enters module `idx`'s arena: 0, or 1 (the module was unloaded), or 2 (this thread
/// cannot have a segment: it is past its thread-local destructors, or the segment cannot be
/// mapped). A thread that finds every segment in use waits for one.
pub extern "C" fn __relax_sb_enter(idx: u32) -> u32 {
    match crate::sandbox::enter_module(idx) {
        Ok(()) => 0,
        Err(crate::sandbox::EnterError::Unloaded) => 1,
        Err(crate::sandbox::EnterError::NoSegment) => 2,
    }
}

/// A wrapper leaves: the state before its entry comes back.
pub extern "C" fn __relax_sb_leave() {
    crate::sandbox::leave();
}

pub extern "C" fn __relax_sb_alloca(size: usize, align: usize) -> usize {
    crate::sandbox::alloca(size as u64, align as u64) as usize
}

fn arena_for(h: u64) -> Option<Arc<crate::sandbox::Arena>> {
    let (idx, gen) = unhandle(h)?;
    let modules = MODULES.lock().unwrap_or_else(|e| e.into_inner());
    let m = modules.get(idx)?;
    if !m.alive || m.gen != gen { return None; }
    m.arena.clone()
}

// The account owns its counters independently of JIT stack frames. Recovery may skip
// a caller's frame; active scopes retain a strong reference rather than a stack pointer.
pub extern "C" fn __relax_budget_new(fuel: u64, growth: u64) -> u64 {
    std::rc::Rc::into_raw(std::rc::Rc::new(std::cell::Cell::new([fuel, growth, 0, 0]))) as u64
}
pub extern "C" fn __relax_budget_drop(token: u64) {
    unsafe { drop(std::rc::Rc::from_raw(token as *const std::cell::Cell<[u64; 4]>)); }
}
pub extern "C" fn __relax_budget_read(token: u64, out: *mut [u64; 4]) {
    unsafe { *out = (*(token as *const std::cell::Cell<[u64; 4]>)).get(); }
}
pub extern "C" fn __relax_budget_reset(token: u64, fuel: u64, growth: u64) {
    unsafe { (*(token as *const std::cell::Cell<[u64; 4]>)).set([fuel, growth, 0, 0]); }
}

pub extern "C" fn __relax_budget_enter(h: u64, token: u64) -> u32 {
    let Some(a) = arena_for(h) else { return 1; };
    crate::sandbox::budget_begin(&a, token);
    0
}

pub extern "C" fn __relax_budget_leave() {
    crate::sandbox::budget_end();
}

struct HostEntry {
    id: u64,
    module: u32,
    ptr: u64,
    ty: String,
    busy: bool,
}

thread_local! {
    static HOSTS: std::cell::RefCell<Vec<HostEntry>> = Default::default();
}
static NEXT_HOST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub extern "C" fn __relax_host_new(h: u64, ptr: u64, ty: *const u8, len: usize) -> u64 {
    let _kept = crate::zone_alloc::kept();
    let Some(a) = arena_for(h) else { return 0; };
    let id = NEXT_HOST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if id == 0 { return 0; }
    HOSTS.with(|s| s.borrow_mut().push(HostEntry {
        id, module: a.module, ptr, ty: String::from_utf8_lossy(unsafe { bytes(ty, len) }).into_owned(), busy: false,
    }));
    id
}

pub extern "C" fn __relax_host_drop(id: u64) {
    HOSTS.with(|s| s.borrow_mut().retain(|e| e.id != id));
}

pub extern "C" fn __relax_host_acquire(id: u64, ty: *const u8, len: usize) -> u64 {
    let module = crate::sandbox::current_module();
    HOSTS.with(|s| {
        let mut s = s.borrow_mut();
        let Some(e) = s.iter_mut().find(|e| e.id == id) else { return 0; };
        if Some(e.module) != module || e.busy || e.ty.as_bytes() != unsafe { bytes(ty, len) } { return 0; }
        e.busy = true;
        e.ptr
    })
}

pub extern "C" fn __relax_host_release(id: u64) {
    HOSTS.with(|s| {
        if let Some(e) = s.borrow_mut().iter_mut().find(|e| e.id == id) { e.busy = false; }
    });
}

pub extern "C" fn __relax_sb_string_copy(p: u64, len: u64, out: *mut u8) -> u32 {
    unsafe { crate::sandbox::string_copy(p, len, out) as u32 }
}

/// A guarded call's start: the sandbox state to come back to.
pub struct GuardMark {
    arena: crate::sandbox::Saved,
    budgets: usize,
    entries: u64,
    hosts: Vec<(u64, bool)>,
}

pub fn guard_mark() -> GuardMark {
    GuardMark {
        arena: crate::sandbox::save(),
        budgets: crate::sandbox::budget_depth(),
        entries: crate::sandbox::entry_depth(),
        hosts: HOSTS.with(|s| s.borrow().iter().map(|e| (e.id, e.busy)).collect()),
    }
}

/// A guarded call's end (also after a fault or a deadline, where no wrapper left).
pub fn guard_reset(m: GuardMark) {
    crate::sandbox::budget_recover(m.budgets);
    crate::sandbox::restore(m.arena);
    crate::sandbox::entry_recover(m.entries);
    HOSTS.with(|s| {
        let mut s = s.borrow_mut();
        s.retain(|e| m.hosts.iter().any(|h| h.0 == e.id));
        for e in s.iter_mut() {
            if let Some(h) = m.hosts.iter().find(|h| h.0 == e.id) { e.busy = h.1; }
        }
    });
}

/// Sandbox statistics for tests and memory reports: [twin code bytes installed (append-only:
/// every version stays), image ro bytes, image rw bytes, arenas live, unloaded modules' windows
/// (reserved, inaccessible, never reused)].
pub extern "C" fn __relax_sb_stats(out: *mut [u64; 5]) {
    let up = jit::current_unit();
    let (ro, rw, n) = if up.is_null() { (0, 0, 0) } else { crate::sandbox::stats(unsafe { &*up }) };
    unsafe { *out = [crate::sandbox::twin_code_bytes(), ro as u64, rw as u64, n as u64, crate::sandbox::dead_arenas() as u64] };
}

/// The `__relax_module_*` entries by name (jit::loader_symbol).
pub fn symbol(name: &[u8]) -> Option<usize> {
    Some(match name {
        b"__relax_budget_new" => __relax_budget_new as *const () as usize,
        b"__relax_budget_drop" => __relax_budget_drop as *const () as usize,
        b"__relax_budget_read" => __relax_budget_read as *const () as usize,
        b"__relax_budget_reset" => __relax_budget_reset as *const () as usize,
        b"__relax_budget_enter" => __relax_budget_enter as *const () as usize,
        b"__relax_budget_leave" => __relax_budget_leave as *const () as usize,
        b"__relax_host_new" => __relax_host_new as *const () as usize,
        b"__relax_host_drop" => __relax_host_drop as *const () as usize,
        b"__relax_host_acquire" => __relax_host_acquire as *const () as usize,
        b"__relax_host_release" => __relax_host_release as *const () as usize,
        b"__relax_sb_string_copy" => __relax_sb_string_copy as *const () as usize,
        b"__relax_module_load" => __relax_module_load as *const () as usize,
        b"__relax_module_load_src" => __relax_module_load_src as *const () as usize,
        b"__relax_module_load_stream" => __relax_module_load_stream as *const () as usize,
        b"__relax_module_stream" => __relax_module_stream as *const () as usize,
        b"__relax_module_stream_settled" => __relax_module_stream_settled as *const () as usize,
        b"__relax_module_stream_hold" => __relax_module_stream_hold as *const () as usize,
        b"__relax_module_get" => __relax_module_get as *const () as usize,
        b"__relax_module_replace" => __relax_module_replace as *const () as usize,
        b"__relax_module_unload" => __relax_module_unload as *const () as usize,
        b"__relax_module_error" => __relax_module_error as *const () as usize,
        b"__relax_sb_enter" => __relax_sb_enter as *const () as usize,
        b"__relax_sb_leave" => __relax_sb_leave as *const () as usize,
        b"__relax_sb_alloca" => __relax_sb_alloca as *const () as usize,
        b"__relax_sb_stats" => __relax_sb_stats as *const () as usize,
        _ => return crate::reload::restart_symbol(name),
    })
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&MODULES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&MODULE_CRATES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&ANY_MODULE_CRATE, std::sync::atomic::AtomicBool::new(false));
    reset(&CHECKING_FROM, std::sync::atomic::AtomicU32::new(u32::MAX));
    reset(&FRONT_REFUSALS, relax_session::sync::Mutex::new(Vec::new()));
    // (keyed by crate and file numbers, which the next run's program numbers anew)
    reset(&SYNTAX_VERDICTS, relax_session::sync::Mutex::new(Vec::new()));
}
