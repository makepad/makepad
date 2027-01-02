//! A replay of rustc_resolve's import resolution over the checked crates (imports.rs
//! `resolve_imports` / `finalize_imports`, ident.rs `resolve_ident_in_scope_set_inner` and the
//! module lookups), `makepad check` only.
//!
//! rustc's resolution is a fixed point in which a name that a glob provides is *undetermined* while
//! a single import of the same name may still define it, an import path through such a name is
//! undetermined too, and an import left undetermined when no progress is made is an error ("cannot
//! determine resolution for the import"). Relax's fixpoint waits the same way
//! (`Program::import_fixpoint`), but where rustc stops it forces one import through and marks what
//! follows (BOUND_SETTLED). The same walk over the scopes (module, extern prelude, std prelude,
//! primitive types) reports `E0659` when two scopes provide different items to an import path. This
//! module re-runs that algorithm on the imports and items Relax collected and reports what rustc
//! reports on top of Relax's own import errors; modules of crates that are not checked are answered
//! by Relax's tables (a crate the checked crates import from is resolved completely). Where the two
//! disagree on an import rustc accepts -- the replay determines another item than Relax bound, or
//! cannot determine one Relax bound without forcing -- that is an internal error of the check.
//!
//! Not modelled (nothing in these crates' imports needs them): macro
//! expansion rounds (every item exists from the start; `expansion` only orders the output of
//! different macros), hygiene, tool modules, derive helpers.
use super::*;
use std::cmp::Ordering;

type DeclId = u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Det { Determined, Undetermined }
use Det::*;

/// rustc's `ControlFlow<Determinacy, Determinacy>` of a scope lookup.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ctl { Break(Det), Continue(Det) }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scope { NonGlobs(u32), Globs(u32), ExternItems, ExternFlags, StdPrelude, Builtin }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScopeSet { All(usize), Module(usize, u32), ModuleAndExternPrelude(usize, u32), ExternPrelude }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shadowing { Restricted, Unrestricted }

/// rustc's `ModuleOrUniformRoot`; a module is a module index, an enum or trait a container.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MoU { Module(u32), Container(DefId), ExternPrelude, ModuleAndExternPrelude(u32), CurrentScope }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Ps { module: u32, exp: u32 }

#[derive(Clone, Copy, Debug)]
struct Summ { vis: BindVis, npm: u32, is_single: bool }

#[derive(Clone, Copy, Debug)]
struct Fin { imp: Option<Summ>, report_private: bool }

enum PathRes { Module(MoU), NonModule, Failed(bool), Indeterminate }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pend { Pending, Ready(Option<DeclId>) }

impl Pend {
    fn decl(self) -> Option<DeclId> { if let Pend::Ready(d) = self { d } else { None } }
}

#[derive(Clone)]
struct Decl {
    /// `Some`: a definition; None with no import: the dummy `Res::Err` binding
    def: Option<DefId>,
    import: Option<(u32, DeclId)>,
    /// the other declaration of a glob ambiguity, and whether a use of it is the lint
    /// `ambiguous_glob_imports` (true) or E0659
    ambiguity: Option<(DeclId, bool)>,
    vis: BindVis,
    vis_max: Option<DeclId>,
    vis_min: Option<DeclId>,
    exp: u32,
}

enum IK {
    Single { source: Sym, target: Sym, decls: [Pend; 3] },
    Glob { max_vis: Option<BindVis> },
}

struct SImp {
    pi: usize,
    module: u32,
    vis: BindVis,
    exp: u32,
    kind: IK,
    path: Vec<(SegKind, Sym)>,
    global: bool,
    imported: Option<MoU>,
    edition: u16,
}

#[derive(Default, Clone)]
struct NameRes {
    single_imports: Vec<u32>,
    non_glob: Option<DeclId>,
    glob: Option<DeclId>,
}

impl NameRes {
    fn determined_decl(&self) -> Option<DeclId> {
        if self.non_glob.is_some() { self.non_glob } else if self.glob.is_some() && self.single_imports.is_empty() { self.glob } else { None }
    }
    fn best_decl(&self) -> Option<DeclId> { self.non_glob.or(self.glob) }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Warn { Glob, Vis }

pub enum SimKind { Error, Lint(&'static str) }

/// A macro the replay resolved: a definition, a std-family built-in, or a hosted entry identity.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MacRes { Def(DefId), Builtin(Sym, bool), ProcMacro(u32) }

/// What a checked module binds in the macro namespace: its own binding (an item or a single import)
/// and its glob binding, with the glob's ambiguity (0 none, 1 an error, 2 the lint ambiguous_glob_imports).
#[derive(Clone, Copy, Default, Debug)]
pub struct MacBinding { pub non_glob: Option<MacRes>, pub glob: Option<MacRes>, pub glob_amb: u8, pub non_glob_vis: BindVis, pub glob_vis: BindVis }

pub struct SimDiag {
    pub file: u32,
    pub pos: u32,
    pub kind: SimKind,
    pub msg: String,
}

struct AmbErr { name: Sym, imp: u32, warning: Option<Warn> }

struct Sim<'a> {
    p: &'a Program,
    own: &'a [bool],
    decls: Vec<Decl>,
    res: crate::fxhash::HashMap<(u32, Sym, usize), usize>,
    resolutions: Vec<NameRes>,
    local_mods: Vec<u32>,
    local_imports: Vec<usize>,
    macro_rules_by_file: Option<crate::fxhash::HashMap<(u32, Sym), Vec<DefId>>>,
    order: crate::fxhash::HashMap<u32, Vec<(Sym, usize)>>,
    imps: Vec<SImp>,
    /// every glob import of a module (resolved or not), in order
    all_globs: crate::fxhash::HashMap<u32, Vec<u32>>,
    glob_importers: crate::fxhash::HashMap<u32, Vec<u32>>,
    propagating: crate::fxhash::HashSet<u32>,
    busy: crate::fxhash::HashSet<(u32, Sym, usize)>,
    // Synthetic macros and DeclIds are identities of this replay only.
    glob_decls: crate::fxhash::HashMap<u32, std::rc::Rc<Vec<(Sym, usize, DeclId)>>>,
    ext_decls: crate::fxhash::HashMap<(u32, Sym, usize), Option<DeclId>>,
    /// the flattened type and value bindings of the unchecked modules a glob of a checked crate read
    ext_tables: HashMap<u32, std::sync::Arc<ExtTable>>,
    /// the registered proc macro names (None: not read yet), and per unchecked module the ones a
    /// walk of its imports can find (`MacroScope::proc_macro_reach`)
    proc_names: std::cell::OnceCell<ProcNames>,
    ext_procs: crate::fxhash::HashMap<u32, std::rc::Rc<crate::fxhash::HashSet<String>>>,
    proc_memo: crate::macros::ProcReach,
    amb: Vec<AmbErr>,
    cannot_determine: Vec<u32>,
    unresolved: Vec<u32>,
    privacy_errors: usize,
    priv_list: Vec<(u32, Sym, DeclId)>,
    hack_applied: bool,
    cur_imp: u32,
    no_prelude: crate::fxhash::HashMap<u32, bool>,
    extern_items: crate::fxhash::HashMap<(u32, Sym), DeclId>,
    dummy: DeclId,
    /// modules whose macro-expanded output is not defined yet
    unexpanded: crate::fxhash::HashSet<u32>,
    indeterminate: Vec<u32>,
    determined: Vec<u32>,
    /// Macros without a collected definition, given synthetic identities for namespace replay.
    synthetic_macros: Vec<MacRes>,
    proc_macros: Vec<(usize, String)>,
}

struct ProcNames {
    registered: crate::fxhash::HashSet<String>,
    // proc_macro_names returns these in deterministic order; only names in the
    // current program can bind. Share them between all its external glob targets.
    symbols: Vec<Sym>,
}

impl ProcNames {
    fn new(p: &Program, names: Vec<String>) -> Self {
        Self { symbols: names.iter().filter_map(|s| p.syms.get(s)).collect(), registered: names.into_iter().collect() }
    }
}

fn ns_type(ns: usize) -> bool { ns == 0 }

#[derive(Clone, Copy, Debug)]
pub(crate) struct ExtEntry {
    name: Sym,
    ns_type: bool,
    def: DefId,
    vis: BindVis,
    amb: bool,
}

/// A finished external module. Single imports read the point index. Globs replay the
/// sorted entries, with cycle-dependent names already resolved at this module's entry.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExtTable {
    types: HashMap<Sym, (DefId, BindVis, bool)>,
    values: HashMap<Sym, (DefId, BindVis, bool)>,
    flat_items: Vec<ExtEntry>,
    flat_macros: Vec<(Sym, DefId)>,
    macro_candidates: Vec<Sym>,
    std_candidates: u8,
}

#[derive(Default)]
struct ExtBuild {
    names: crate::fxhash::HashMap<(Sym, bool), (DefId, BindVis)>,
    contested: crate::fxhash::HashSet<(Sym, bool)>,
    ambiguous: crate::fxhash::HashSet<(Sym, bool)>,
    macro_candidates: crate::fxhash::HashSet<Sym>,
    std_candidates: u8,
}

impl ExtTable {
    fn answer(&self, name: Sym, ty: bool) -> (Option<(DefId, BindVis)>, bool) {
        let map = if ty { &self.types } else { &self.values };
        map.get(&name).map_or((None, false), |&(d, vis, amb)| (Some((d, vis)), amb))
    }
}

/// The bang macros of the std family's modules as rustc's library defines them (Relax implements them
/// by name, builtins.rs): core's prelude (library/core/src/prelude/v1.rs), std's (std/src/prelude/v1.rs),
/// and the crate roots. A macro's identity is its name -- std's and alloc's re-export core's (or
/// alloc's) macro -- except `panic`: std's `std_panic` and core's `core_panic` are two macros (rust#147319).
const CORE_PRELUDE_MACROS: &[&str] = &[
    "assert", "assert_eq", "assert_ne", "cfg", "column", "compile_error", "concat", "debug_assert", "debug_assert_eq",
    "debug_assert_ne", "file", "format_args", "include", "include_bytes", "include_str", "line", "matches", "module_path",
    "option_env", "stringify", "todo", "try", "unimplemented", "unreachable", "write", "writeln", "env", "panic",
    "cfg_select", "concat_bytes", "const_format_args", "log_syntax", "pattern_type", "trace_macros",
];
const STD_PRELUDE_MACROS: &[&str] = &[
    "assert", "assert_eq", "assert_ne", "cfg", "column", "compile_error", "concat", "debug_assert", "debug_assert_eq",
    "debug_assert_ne", "env", "file", "format_args", "include", "include_bytes", "include_str", "line", "matches",
    "module_path", "option_env", "stringify", "todo", "try", "unimplemented", "unreachable", "write", "writeln",
    "dbg", "eprint", "eprintln", "format", "is_x86_feature_detected", "print", "println", "thread_local", "vec", "panic",
    "cfg_select", "concat_bytes", "const_format_args", "log_syntax", "trace_macros",
];
const ALLOC_ROOT_MACROS: &[&str] = &["format", "vec"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum StdMacros { Core, Std, Alloc }

impl StdMacros {
    fn names(self) -> &'static [&'static str] {
        match self { StdMacros::Core => CORE_PRELUDE_MACROS, StdMacros::Std => STD_PRELUDE_MACROS, StdMacros::Alloc => ALLOC_ROOT_MACROS }
    }
}

/// A synthetic definition id of a built-in or hosted macro (index `k` of `Sim::synthetic_macros`).
fn synthetic_macro_id(k: usize) -> DefId { DefId(u32::MAX - 1 - k as u32) }

impl Program {
    /// What rustc's import resolution reports for the imports of the checked crates beyond the
    /// errors Relax's own resolution found (see the module comment); the glob ambiguities it
    /// found become the answer of `glob_ambiguity` for the checked modules.
    pub fn run_import_sim(&mut self, own: &[bool]) {
        let prev = super::pause_import_uses();
        self.sim_ambiguity = None; // External lookup reads the current module graph.
        let mut cached = std::mem::take(&mut self.rsim_ext_cache);
        cached.retain(|&m, _| !own.get(self.mods[m as usize].krate as usize).copied().unwrap_or(false));
        let (out, amb, macros, cached) = {
            let mut sim = Sim::new(self, own);
            sim.ext_tables = cached;
            sim.init(false);
            sim.resolve_imports();
            sim.unexpanded.clear();
            sim.init(true);
            sim.resolve_imports();
            let out = sim.finalize_imports();
            let chains = sim.chain_summaries();
            (out, sim.ambiguity_table(&chains), sim.macro_table(&chains), sim.ext_tables)
        };
        self.rsim_ext_cache = cached;
        self.rsim_ext_cache.retain(|&m, _| !own.get(self.mods[m as usize].krate as usize).copied().unwrap_or(false));
        self.sim_macros = Some(macros);
        super::resume_import_uses(prev);
        self.sim_own = own.to_vec();
        self.sim_ambiguity = Some(amb);
        self.sim_diags = Some(out);
        self.glob_amb_cache.clear();
    }
}

/// A finding of `macro_call_ambiguities`: (file, position, the lint's name or None for an error, message).
pub type MacroCallDiag = (u32, u32, Option<&'static str>, String);

impl Program {
    /// rustc_resolve ident.rs `resolve_ident_in_scope_set_inner` for the single-name bang macro calls of
    /// the checked crates (`calls`: the parser's record), over the replay's macro namespace: the scopes
    /// are the call's module and its lexical parents (non-glob, then glob bindings), then the injected
    /// prelude. A first result from a glob that a later scope answers with another macro is ambiguous
    /// (GlobVsOuter, E0659) -- the lint `ambiguous_panic_imports` when that is core's against std's
    /// `panic` from the prelude (rust#147319) --, and a glob binding that is itself ambiguous is E0659 or
    /// the lint `ambiguous_glob_imports`. Not modelled: hygiene, the macro_use prelude, the
    /// expansion-order kinds (MoreExpandedVsOuter, GlobVsExpanded).
    pub fn macro_call_ambiguities(&self, calls: Vec<(String, u32, String)>, own: &[bool]) -> Vec<MacroCallDiag> {
        let mut out = Vec::new();
        let Some(table) = self.sim_macros.as_ref() else { return out };
        if table.is_empty() { return out; }
        // names some checked module binds through a glob: only their calls can be ambiguous
        let globbed: crate::fxhash::HashSet<Sym> = table.iter().filter(|(_, b)| b.glob.is_some()).map(|(&(_, n), _)| n).collect();
        if globbed.is_empty() { return out; }
        // (each path's first file, as a search of the paths finds it)
        let mut by_path: crate::fxhash::HashMap<&str, u32> = Default::default();
        for (i, p) in self.file_paths.iter().enumerate() {
            if self.is_current_version(i as u32) { by_path.entry(p.as_str()).or_insert(i as u32); }
        }
        let mut seen = crate::fxhash::HashSet::default();
        let mut todo: Vec<(u32, u32, Sym, u32)> = Vec::new();
        for (path, pos, name) in calls {
            let Some(name) = self.syms.get(&name) else { continue };
            if !globbed.contains(&name) { continue; }
            let Some(&file) = by_path.get(path.as_str()) else { continue };
            let krate = self.file_crate.get(file as usize).copied().unwrap_or(u32::MAX);
            if !own.get(krate as usize).copied().unwrap_or(false) || !seen.insert((file, pos)) { continue; }
            todo.push((file, pos, name, krate));
        }
        if todo.is_empty() { return out; }
        let ix = CallScopes::new(self, todo.iter().map(|t| t.0).collect());
        for (file, pos, name, krate) in todo {
            let Some(module) = ix.call_module(self, file, pos) else { continue };
            if ix.textual_macro_at(self, module, file, pos, name) { continue; }
            if let Some(d) = self.macro_call_ambiguity(table, module, krate, name) { out.push((file, pos, d.0, d.1)); }
        }
        out
    }

    fn macro_call_ambiguity(&self, table: &HashMap<(u32, Sym), MacBinding>, module: u32, krate: u32, name: Sym) -> Option<(Option<&'static str>, String)> {
        #[derive(Clone, Copy, PartialEq)]
        enum S { NonGlobs(u32), Globs(u32), Prelude }
        let n = self.syms.str(name);
        let mut found: Vec<(MacRes, S, u8)> = Vec::new();
        let mut m = Some(module);
        let mut results: Vec<(MacRes, S, u8)> = Vec::new();
        while let Some(x) = m {
            if let Some(b) = table.get(&(x, name)) {
                if let Some(r) = b.non_glob { results.push((r, S::NonGlobs(x), 0)); }
                if let Some(r) = b.glob { results.push((r, S::Globs(x), b.glob_amb)); }
            }
            m = self.mods[x as usize].lexical_parent;
        }
        // the injected prelude: std's, core's under #![no_std], none under #![no_core]
        let root = self.crates[krate as usize].root_mod;
        if let Some(f) = self.files.get(self.mods[root as usize].file as usize) {
            let has = |a: &str| f.ast.root_attrs.iter().any(|x| x.inner && x.toks.hi > x.toks.lo && f.tok_text(x.toks.lo) == a);
            if !has("no_core") {
                let std = !has("no_std");
                let set: &[&str] = if std { STD_PRELUDE_MACROS } else { CORE_PRELUDE_MACROS };
                if set.contains(&n) { results.push((MacRes::Builtin(name, std && n == "panic"), S::Prelude, 0)); }
            }
        }
        for (r, sc, amb) in results {
            let Some(&(inner, inner_sc, inner_amb)) = found.first() else {
                found.push((r, sc, amb));
                // the binding a use finds is a glob's ambiguous one: record_use's error
                if amb == 1 { return Some((None, format!("E0659: `{n}` is ambiguous"))); }
                if amb == 2 { return Some((Some("ambiguous_glob_imports"), format!("`{n}` is ambiguous"))); }
                continue;
            };
            let _ = inner_amb;
            if r != inner && matches!(inner_sc, S::Globs(_)) {
                // issue_149681_hack: a glob binding behind a non-glob binding of the same module
                if let S::Globs(m1) = sc { if found[1..].iter().any(|(_, s, _)| *s == S::NonGlobs(m1)) { found.push((r, sc, amb)); continue; } }
                let pair = |a: MacRes, b: MacRes| matches!((a, b), (MacRes::Builtin(x, true), MacRes::Builtin(y, false)) if x == y);
                let panic_hack = self.crates[krate as usize].edition <= 2024 && n == "panic" && sc == S::Prelude && (pair(r, inner) || pair(inner, r));
                return Some(if panic_hack { (Some("ambiguous_panic_imports"), format!("`{n}` is ambiguous")) } else { (None, format!("E0659: `{n}` is ambiguous")) });
            }
            found.push((r, sc, amb));
        }
        None
    }
}

impl<'a> Sim<'a> {
    fn new(p: &'a Program, own: &'a [bool]) -> Self {
        let local_mods: Vec<_> = (0..p.mods.len() as u32).filter(|&m| own.get(p.mods[m as usize].krate as usize).copied().unwrap_or(false)).collect();
        let mut local_imports: Vec<_> = local_mods.iter().filter_map(|m| p.imports_of_module.get(m))
            .flatten().map(|&i| i as usize).collect();
        // Preserve the original cross-module import order, including nested block imports.
        local_imports.sort_unstable();
        let mut s = Sim {
            p, own, local_mods, local_imports, macro_rules_by_file: None, resolutions: Vec::new(),
            decls: Vec::new(),
            res: Default::default(), order: Default::default(), imps: Vec::new(),
            all_globs: Default::default(), glob_importers: Default::default(), propagating: Default::default(),
            busy: Default::default(), glob_decls: Default::default(), ext_decls: Default::default(),
            ext_tables: Default::default(), proc_names: Default::default(), ext_procs: Default::default(), proc_memo: Default::default(),
            amb: Vec::new(), cannot_determine: Vec::new(), unresolved: Vec::new(), privacy_errors: 0, priv_list: Vec::new(), hack_applied: false, cur_imp: 0,
            no_prelude: Default::default(), extern_items: Default::default(), dummy: 0, unexpanded: Default::default(),
            indeterminate: Vec::new(), determined: Vec::new(), synthetic_macros: Vec::new(), proc_macros: Vec::new(),
        };
        s.dummy = s.alloc(Decl { def: None, import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp: 0 });
        s
    }

    fn alloc(&mut self, d: Decl) -> DeclId {
        self.decls.push(d);
        self.decls.len() as u32 - 1
    }

    fn local(&self, m: u32) -> bool {
        self.own.get(self.p.mods[m as usize].krate as usize).copied().unwrap_or(false)
    }

    fn edition_of(&self, m: u32) -> u16 { self.p.crates[self.p.mods[m as usize].krate as usize].edition }

    fn root_of(&self, m: u32) -> u32 { self.p.crates[self.p.mods[m as usize].krate as usize].root_mod }

    // ------------------------------------------------------------------ visibility

    fn in_module(&self, to: u32, x: u32) -> bool { self.p.in_module(to, x) }

    fn accessible(&self, v: BindVis, from: u32) -> bool { self.p.vis_visible(v, from) }

    fn vis_cmp(&self, a: BindVis, b: BindVis) -> Option<Ordering> {
        match (a, b) {
            (None, None) => Some(Ordering::Equal),
            (None, Some(_)) => Some(Ordering::Greater),
            (Some(_), None) => Some(Ordering::Less),
            (Some(x), Some(y)) => {
                if x == y { Some(Ordering::Equal) }
                else if self.in_module(y, x) { Some(Ordering::Greater) }
                else if self.in_module(x, y) { Some(Ordering::Less) }
                else { None }
            }
        }
    }

    fn greater_than(&self, a: BindVis, b: BindVis) -> bool { self.vis_cmp(a, b) == Some(Ordering::Greater) }

    fn dvis(&self, d: DeclId) -> BindVis {
        match self.decls[d as usize].vis_max { Some(m) => self.dvis(m), None => self.decls[d as usize].vis }
    }

    fn dmin_vis(&self, d: DeclId) -> BindVis {
        match self.decls[d as usize].vis_min { Some(m) => self.dvis(m), None => self.decls[d as usize].vis }
    }

    // ------------------------------------------------------------------ declarations

    fn dres(&self, d: DeclId) -> Option<DefId> {
        let dd = &self.decls[d as usize];
        match dd.import { Some((_, src)) => self.dres(src), None => dd.def }
    }

    fn is_glob_decl(&self, d: DeclId) -> bool {
        match self.decls[d as usize].import { Some((i, _)) => matches!(self.imps[i as usize].kind, IK::Glob { .. }), None => false }
    }

    fn is_ambiguity_recursive(&self, d: DeclId) -> bool {
        let dd = &self.decls[d as usize];
        dd.ambiguity.is_some() || dd.import.map_or(false, |(_, s)| self.is_ambiguity_recursive(s))
    }

    fn is_extern_crate_import(&self, d: DeclId) -> bool {
        // `extern crate` imports are planted with an `ext` Program import
        match self.decls[d as usize].import {
            Some((i, _)) => self.p.imports[self.imps_pi(i)].ext,
            None => false,
        }
    }

    fn imps_pi(&self, i: u32) -> usize { self.imps[i as usize].pi }

    fn ext_decl(&mut self, m: u32, name: Sym, ns: usize) -> Option<DeclId> {
        if let Some(r) = self.ext_decls.get(&(m, name, ns)) { return *r; }
        let r = if ns == 2 {
            self.ext_macro(m, name).map(|d| self.alloc(Decl { def: Some(d), import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp: 0 }))
        } else {
            // a module a glob read answers from its flattened table; a single name of another
            // module, and a contested one, is looked up as it is
            let p = self.p;
            let lookup = || p.lookup_in_module_vis(m, name, ns_type(ns), &mut GlobQuery { precise: true, ..Default::default() });
            let ambiguous = || p.glob_ambiguity(m, name, ns_type(ns), m, false) != 0;
            let (found, amb) = match self.ext_tables.get(&m).map(|t| t.answer(name, ns_type(ns))) {
                Some(a) => {
                    debug_assert_eq!(a.0, lookup(), "the flattened table of module {m} for `{}`", p.syms.str(name));
                    debug_assert!(a.0.is_none() || a.1 == ambiguous(), "the flattened table's ambiguity of module {m} for `{}`", p.syms.str(name));
                    a
                }
                None => { let f = lookup(); let a = f.is_some() && ambiguous(); (f, a) }
            };
            // an ambiguous child of an extern module: its other binding is not needed (only that
            // there is one), and its use is always the lint (build_reduced_graph.rs `define_extern`)
            let dummy = self.dummy;
            found.map(|(d, v)| self.alloc(Decl { def: Some(d), import: None, ambiguity: amb.then_some((dummy, true)), vis: v, vis_max: None, vis_min: None, exp: 0 }))
        };
        self.ext_decls.insert((m, name, ns), r);
        r
    }

    /// Builds the flattened table (ExtTable) of unchecked module `t` and of every module its globs
    /// reach: Tarjan's components of the glob graph, each after the components it reads.
    fn build_ext_table(&mut self, t: u32) {
        if self.ext_tables.contains_key(&t) { return; }
        let p = self.p;
        let targets = |m: u32| -> Vec<u32> {
            p.mods[m as usize].globs().iter().filter_map(|&(g, _)| { let gd = p.def(g); (gd.kind == DefKind::Mod).then_some(gd.sub) }).collect()
        };
        let mut index: crate::fxhash::HashMap<u32, u32> = Default::default();
        let mut low: crate::fxhash::HashMap<u32, u32> = Default::default();
        let mut on_stack: crate::fxhash::HashSet<u32> = Default::default();
        let mut stack: Vec<u32> = Vec::new();
        let mut comps: Vec<Vec<u32>> = Vec::new();
        let mut walk: Vec<(u32, Vec<u32>, usize)> = vec![(t, targets(t), 0)];
        index.insert(t, 0);
        low.insert(t, 0);
        stack.push(t);
        on_stack.insert(t);
        let mut next = 1;
        while let Some(top) = walk.last_mut() {
            let m = top.0;
            if top.2 < top.1.len() {
                let w = top.1[top.2];
                top.2 += 1;
                if self.ext_tables.contains_key(&w) { continue; }
                match index.get(&w) {
                    Some(&wi) => if on_stack.contains(&w) { low.insert(m, low[&m].min(wi)); },
                    None => {
                        index.insert(w, next);
                        low.insert(w, next);
                        next += 1;
                        stack.push(w);
                        on_stack.insert(w);
                        walk.push((w, targets(w), 0));
                    }
                }
                continue;
            }
            walk.pop();
            if let Some(parent) = walk.last() { low.insert(parent.0, low[&parent.0].min(low[&m])); }
            if low[&m] == index[&m] {
                let mut comp = Vec::new();
                while let Some(x) = stack.pop() {
                    on_stack.remove(&x);
                    comp.push(x);
                    if x == m { break; }
                }
                comps.push(comp);
            }
        }
        for comp in comps { self.table_component(&comp); }
    }

    /// The tables of one component of the glob graph. A cycle's start from nothing bound inside
    /// it (what a lookup's first pass answers for a module it is still looking through) and are
    /// folded again until they hold; then one more fold finds its contested names.
    fn table_component(&mut self, comp: &[u32]) {
        let p = self.p;
        let cyclic = comp.len() > 1 || p.mods[comp[0] as usize].globs().iter().any(|&(g, _)| { let gd = p.def(g); gd.kind == DefKind::Mod && gd.sub == comp[0] });
        let mut work: crate::fxhash::HashMap<u32, ExtBuild> = comp.iter().map(|&m| (m, ExtBuild::default())).collect();
        if !cyclic {
            let t = self.fold_ext(comp[0], &work, None);
            self.finish_ext_table(comp[0], t);
            return;
        }
        let mut settled = false;
        for _ in 0..comp.len() + 2 {
            let mut changed = false;
            for &m in comp {
                let t = self.fold_ext(m, &work, None);
                changed |= t.macro_candidates != work[&m].macro_candidates || t.std_candidates != work[&m].std_candidates || t.names != work[&m].names || t.ambiguous != work[&m].ambiguous;
                work.insert(m, t);
            }
            if !changed { settled = true; break; }
        }
        let mut contest = crate::fxhash::HashSet::default();
        if settled {
            for &m in comp { self.fold_ext(m, &work, Some(&mut contest)); }
        } else {
            // Precise DFS may choose a different entry to an unsettled cycle. Consider
            // every candidate reachable from this component, even if its last fold lost it.
            for &m in comp {
                let md = &p.mods[m as usize];
                contest.extend(md.types.keys().map(|&n| (n, true)));
                contest.extend(md.values.keys().map(|&n| (n, false)));
                for &(g, _) in md.globs() {
                    let d = p.def(g);
                    match d.kind {
                        DefKind::Mod => if let Some(t) = self.ext_tables.get(&d.sub) {
                            contest.extend(t.flat_items.iter().map(|e| (e.name, e.ns_type)));
                        },
                        DefKind::Enum => for &v in &p.variants[d.sub as usize] {
                            contest.insert((p.def(v).name, true));
                            if !p.variant_is_struct(v) { contest.insert((p.def(v).name, false)); }
                        },
                        _ => {}
                    }
                }
            }
        }
        for &m in comp {
            let mut t = work.remove(&m).unwrap_or_default();
            let md = &p.mods[m as usize];
            t.contested.extend(contest.iter().filter(|k| !(if k.1 { md.types.contains_key(&k.0) } else { md.values.contains_key(&k.0) })));
            self.finish_ext_table(m, t);
        }
    }

    fn finish_ext_table(&mut self, m: u32, mut t: ExtBuild) {
        let p = self.p;
        // A contested name depends on the entry to the cycle. Use the same point lookup
        // as a single import, once for this table, before publishing it to later replays.
        for (name, ty) in t.contested {
            let key = (name, ty);
            if let Some(binding) = p.lookup_in_module_vis(m, name, ty, &mut GlobQuery { precise: true, ..Default::default() }) {
                t.names.insert(key, binding);
                if p.glob_ambiguity(m, name, ty, m, false) != 0 { t.ambiguous.insert(key); } else { t.ambiguous.remove(&key); }
            } else {
                t.names.remove(&key);
                t.ambiguous.remove(&key);
            }
        }
        let mut table = ExtTable {
            flat_items: Vec::with_capacity(t.names.len()),
            flat_macros: p.mods[m as usize].macros().iter().map(|(&n, &d)| (n, d)).collect(),
            macro_candidates: t.macro_candidates.into_iter().collect(),
            std_candidates: t.std_candidates,
            ..Default::default()
        };
        for ((name, ns_type), (def, vis)) in t.names {
            let amb = t.ambiguous.contains(&(name, ns_type));
            let map = if ns_type { &mut table.types } else { &mut table.values };
            map.insert(name, (def, vis, amb));
            table.flat_items.push(ExtEntry { name, ns_type, def, vis, amb });
        }
        table.flat_items.sort_unstable_by_key(|e| (e.name, !e.ns_type));
        table.flat_macros.sort_unstable();
        table.macro_candidates.sort_unstable();
        self.ext_tables.insert(m, std::sync::Arc::new(table));
    }

    /// Module `m`'s table from the tables of its glob targets (`work`: a cycle's tables so far; the
    /// rest are built): its own bindings, then each glob's, as `lookup_in_module_globs` takes them
    /// -- visible to `m`, at most as visible as the glob, the first one found unless the same
    /// definition comes again more visible. `contest` collects the names two globs give different
    /// definitions, or visibilities neither of which is the wider; `ambiguous` the names two visible
    /// globs give different definitions, and those whose binding a glob brings from a module that
    /// has the name ambiguous -- as rustc 1.100's `select_glob_decl` keeps it: the first glob's,
    /// or a later one's of the same definition at the first one's visibility. A binding the glob's
    /// module holds that `m` cannot see is no import of `m`, nor its ambiguity (a private module's
    /// two globs of `shader` under the crate root's `pub use that::*`, beside a visible `shader`).
    fn fold_ext(&self, m: u32, work: &crate::fxhash::HashMap<u32, ExtBuild>, mut contest: Option<&mut crate::fxhash::HashSet<(Sym, bool)>>) -> ExtBuild {
        use std::collections::hash_map::Entry;
        let p = self.p;
        let md = &p.mods[m as usize];
        let own = |k: &(Sym, bool)| if k.1 { md.types.contains_key(&k.0) } else { md.values.contains_key(&k.0) };
        let mut t = ExtBuild::default();
        t.macro_candidates.extend(md.macros().keys().copied());
        if let Some(set) = self.std_macro_module(m) { t.std_candidates |= 1 << (set as u8); }
        for (&n, &d) in &md.types { t.names.insert((n, true), (d, p.precise_vis(m, n, true, d))); }
        for (&n, &d) in &md.values { t.names.insert((n, false), (d, p.precise_vis(m, n, false, d))); }
        // the visibility of each name's first glob binding (rustc's `old_glob_decl.vis()`: a later
        // binding of the same definition at another visibility changes no ambiguity)
        let mut first_vis: crate::fxhash::HashMap<(Sym, bool), BindVis> = Default::default();
        for &(g, gv) in md.globs() {
            let gd = p.def(g);
            // `amb`: the glob's module has the name ambiguous
            let mut take = |t: &mut ExtBuild, k: (Sym, bool), d: DefId, v: BindVis, amb: bool| {
                if own(&k) || !p.vis_visible(v, m) { return; }
                let v = p.vis_min(gv, v);
                match t.names.entry(k) {
                    Entry::Vacant(e) => {
                        e.insert((d, v));
                        first_vis.insert(k, v);
                        if amb { t.ambiguous.insert(k); }
                    }
                    Entry::Occupied(mut e) => {
                        let (bd, bv) = *e.get();
                        if bd != d || (amb && first_vis.get(&k) == Some(&v)) { t.ambiguous.insert(k); }
                        if bd == d && p.vis_wider(v, bv) {
                            e.insert((d, v));
                        } else if bd != d || (v != bv && !p.vis_wider(bv, v)) {
                            if let Some(c) = contest.as_deref_mut() { c.insert(k); }
                        }
                    }
                }
            };
            match gd.kind {
                DefKind::Mod => {
                    if let Some(src) = work.get(&gd.sub) {
                        for (&k, &(d, v)) in &src.names { take(&mut t, k, d, v, src.ambiguous.contains(&k)); }
                        t.macro_candidates.extend(&src.macro_candidates);
                        t.std_candidates |= src.std_candidates;
                    } else {
                        let src = &self.ext_tables[&gd.sub];
                        for e in &src.flat_items { take(&mut t, (e.name, e.ns_type), e.def, e.vis, e.amb); }
                        t.macro_candidates.extend(&src.macro_candidates);
                        t.std_candidates |= src.std_candidates;
                    }
                }
                DefKind::Enum => {
                    for &v in &p.variants[gd.sub as usize] {
                        let n = p.def(v).name;
                        take(&mut t, (n, true), v, None, false);
                        if !p.variant_is_struct(v) {
                            take(&mut t, (n, false), v, None, false);
                        }
                    }
                }
                _ => {}
            }
        }
        t
    }

    /// Which std-family macro set module `m` holds: the roots of core / std / alloc and the modules of
    /// their `prelude` (v1, rust_20NN).
    fn std_macro_module(&self, m: u32) -> Option<StdMacros> {
        let md = &self.p.mods[m as usize];
        if md.lexical_parent.is_some() { return None; }
        let krate = match self.p.syms.str(self.p.crates[md.krate as usize].name) { "core" => StdMacros::Core, "std" => StdMacros::Std, "alloc" => StdMacros::Alloc, _ => return None };
        let root = self.root_of(m);
        if m == root { return Some(krate); }
        let par = md.parent_mod?;
        let pd = self.p.def(self.p.mods[par as usize].def);
        let in_prelude = self.p.mods[par as usize].parent_mod == Some(root) && self.p.syms.str(pd.name) == "prelude";
        let own = self.p.syms.str(self.p.def(md.def).name);
        (krate != StdMacros::Alloc && in_prelude && (own == "v1" || own.starts_with("rust_20"))).then_some(krate)
    }

    /// The macro `name` of the prelude rustc injects into `module`'s crate: `std::prelude::rust_20NN`,
    /// core's under `#![no_std]`, none under `#![no_core]` (rustc_builtin_macros standard_library_imports).
    fn macro_prelude(&mut self, module: u32, name: Sym) -> Option<DeclId> {
        let krate = self.p.mods[module as usize].krate;
        let root = self.p.crates[krate as usize].root_mod;
        let f = self.p.files.get(self.p.mods[root as usize].file as usize)?;
        let has = |n: &str| f.ast.root_attrs.iter().any(|a| a.inner && a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == n);
        if has("no_core") { return None; }
        let set = if has("no_std") { StdMacros::Core } else { StdMacros::Std };
        let n = self.p.syms.str(name);
        if !set.names().contains(&n) { return None; }
        let d = self.builtin_macro(name, set == StdMacros::Std && n == "panic");
        Some(self.alloc(Decl { def: Some(d), import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp: 0 }))
    }

    fn builtin_macro(&mut self, name: Sym, std_panic: bool) -> DefId {
        self.synthetic_macro(MacRes::Builtin(name, std_panic))
    }

    fn synthetic_macro(&mut self, key: MacRes) -> DefId {
        let k = match self.synthetic_macros.iter().position(|x| *x == key) { Some(k) => k, None => { self.synthetic_macros.push(key); self.synthetic_macros.len() - 1 } };
        synthetic_macro_id(k)
    }

    /// The macro `name` of an unchecked module: a `#[macro_export]` macro_rules! of a crate root, or a
    /// built-in of the std family, or a registered proc macro through its public re-exports.
    fn ext_macro(&mut self, m: u32, name: Sym) -> Option<DefId> {
        if let Some(&d) = self.p.mods[m as usize].macros().get(&name) { return Some(d); }
        let n = self.p.syms.str(name);
        if let Some(set) = self.std_macro_module(m) {
            if set.names().contains(&n) { return Some(self.builtin_macro(name, set == StdMacros::Std && n == "panic")); }
        }
        // a walk finds a proc macro only under a registered name, or one an import renames on the
        // way: a registered name no import of the module's reach binds has no walk to find it, nor
        // has a name that is neither registered nor renamed to (most imported names: types,
        // functions, modules)
        let registered = self.proc_names.get_or_init(|| ProcNames::new(self.p, crate::macro_reg::proc_macro_names())).registered.contains(n);
        if if registered { !self.ext_procs(m).contains(n) } else { !self.p.macros.renames.contains(n) } {
            #[cfg(debug_assertions)]
            assert_eq!(self.ext_macro_walk(m, n), None, "the proc macro reach of module {m} for `{n}`");
            return None;
        }
        let md = &self.p.mods[m as usize];
        let krate = self.p.syms.str(self.p.crates[md.krate as usize].name);
        let module = self.p.def_path(md.def);
        let scope = crate::macros::MacroScope::new(self.p.macros.clone());
        for kind in [crate::macro_reg::Kind::Bang, crate::macro_reg::Kind::Attr, crate::macro_reg::Kind::Derive] {
            if let Some(entry) = scope.proc_macro_path(krate, &module, &[n.to_string()], kind, &mut Default::default()) {
                let key = (entry.unit, entry.fname);
                let k = match self.proc_macros.iter().position(|x| *x == key) { Some(k) => k, None => { self.proc_macros.push(key); self.proc_macros.len() - 1 } };
                return Some(self.synthetic_macro(MacRes::ProcMacro(k as u32)));
            }
        }
        None
    }

    /// The registered proc macro names a walk of unchecked module `m`'s imports can find
    /// (`MacroScope::proc_macro_reach`, as its own crate sees it), once per module.
    fn ext_procs(&mut self, m: u32) -> std::rc::Rc<crate::fxhash::HashSet<String>> {
        if let Some(x) = self.ext_procs.get(&m) { return x.clone(); }
        let md = &self.p.mods[m as usize];
        let krate = self.p.syms.str(self.p.crates[md.krate as usize].name);
        let module = self.p.def_path(md.def);
        let scope = crate::macros::MacroScope::new(self.p.macros.clone());
        let names = &self.proc_names.get_or_init(|| ProcNames::new(self.p, crate::macro_reg::proc_macro_names())).registered;
        let r = scope.proc_macro_reach(krate, &module, names, &mut self.proc_memo);
        self.ext_procs.insert(m, r.clone());
        r
    }

    /// The proc macro `name` of module `m` by a walk of its imports for that name alone (for the
    /// debug check of the reach filter).
    #[cfg(debug_assertions)]
    fn ext_macro_walk(&self, m: u32, n: &str) -> Option<(usize, String)> {
        let md = &self.p.mods[m as usize];
        let krate = self.p.syms.str(self.p.crates[md.krate as usize].name);
        let module = self.p.def_path(md.def);
        let scope = crate::macros::MacroScope::new(self.p.macros.clone());
        [crate::macro_reg::Kind::Bang, crate::macro_reg::Kind::Attr, crate::macro_reg::Kind::Derive].into_iter()
            .find_map(|kind| scope.proc_macro_path(krate, &module, &[n.to_string()], kind, &mut Default::default()))
            .map(|e| (e.unit, e.fname))
    }

    /// rustc's MacroRules scopes at import `i`: a `macro_rules! name` written before it in its file, in its
    /// module or an enclosing one.
    fn textual_macro_rules(&mut self, i: u32, name: Sym) -> Option<DeclId> {
        let pim = &self.p.imports[self.imps[i as usize].pi];
        let (file, pos) = (pim.file, pim.pos);
        let mut chain = Vec::new();
        let mut m = Some(self.imps[i as usize].module);
        while let Some(x) = m { chain.push(self.p.mods[x as usize].def); m = self.p.mods[x as usize].lexical_parent.or(self.p.mods[x as usize].parent_mod); }
        let f = self.p.files.get(file as usize)?;
        let index = self.macro_rules_by_file.get_or_insert_with(|| {
            let mut index: crate::fxhash::HashMap<_, Vec<_>> = Default::default();
            for (i, d) in self.p.defs.iter().enumerate() {
                if d.kind == DefKind::MacroRules { index.entry((d.file, d.name)).or_default().push(DefId(i as u32)); }
            }
            index
        });
        let mut best: Option<(u32, DefId)> = None;
        for &id in index.get(&(file, name))? {
            let d = self.p.def(id);
            if !chain.contains(&d.parent) { continue; }
            let lo = f.ast.item(d.item).lo;
            if lo < pos && best.map_or(true, |(b, _)| lo > b) { best = Some((lo, id)); }
        }
        let (_, d) = best?;
        Some(self.alloc(Decl { def: Some(d), import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp: 0 }))
    }

    fn container_decl(&mut self, c: DefId, name: Sym, ns: usize) -> Option<DeclId> {
        let d = self.p.lookup_in_container(c, name, ns_type(ns))?;
        Some(self.alloc(Decl { def: Some(d), import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp: 0 }))
    }

    fn import_decl_vis_ext(&self, decl: DeclId, imp: u32, min: bool) -> BindVis {
        let im = &self.imps[imp as usize];
        let decl_vis = if min { self.dmin_vis(decl) } else { self.dvis(decl) };
        let ord = self.vis_cmp(decl_vis, im.vis);
        let is_single = matches!(im.kind, IK::Single { .. });
        let hack = is_single && im.vis.is_none() && self.is_extern_crate_import(decl);
        let npm = self.p.mods[im.module as usize].normal;
        if ord == Some(Ordering::Less) && self.accessible(decl_vis, npm) && !hack { decl_vis } else { im.vis }
    }

    fn import_decl_vis(&self, decl: DeclId, imp: u32) -> BindVis { self.import_decl_vis_ext(decl, imp, false) }

    fn new_import_decl(&mut self, decl: DeclId, imp: u32) -> DeclId {
        let vis = self.import_decl_vis(decl, imp);
        let im = &self.imps[imp as usize];
        let exp = im.exp;
        let own_vis = im.vis;
        let update = match im.kind { IK::Glob { max_vis } => Some(max_vis), _ => None };
        if let Some(max) = update {
            if vis == own_vis || max.map_or(true, |mv| self.greater_than(vis, mv)) {
                if let IK::Glob { max_vis } = &mut self.imps[imp as usize].kind { *max_vis = Some(vis); }
            }
        }
        self.alloc(Decl { def: None, import: Some((imp, decl)), ambiguity: None, vis, vis_max: None, vis_min: None, exp })
    }

    fn remove_same_import(&self, d1: DeclId, d2: DeclId) -> (DeclId, DeclId) {
        if let (Some((i1, n1)), Some((i2, n2))) = (self.decls[d1 as usize].import, self.decls[d2 as usize].import) {
            if i1 == i2 { return self.remove_same_import(n1, n2); }
        }
        (d1, d2)
    }

    /// rustc_resolve imports.rs `select_glob_decl`: which of two glob declarations of a name a module
    /// keeps. Two different items are an ambiguity a use reports as E0659 (rustc's lint exceptions for
    /// four old crate versions -- noise, rustybuzz, pdf, net2 -- are not modelled); a glob that brings
    /// an ambiguous declaration over a plain one of the same item, or a re-fetched one that kept the
    /// old one's, is the lint `ambiguous_glob_imports`.
    fn select_glob_decl(&mut self, old: DeclId, new: DeclId) -> DeclId {
        let (_, deep) = self.remove_same_import(old, new);
        if deep != new {
            if let Some((a, _)) = self.decls[old as usize].ambiguity {
                if self.decls[new as usize].ambiguity.is_none() { self.decls[new as usize].ambiguity = Some((a, true)); }
            }
            new
        } else if self.dres(new) != self.dres(old) {
            self.decls[old as usize].ambiguity = Some((new, false));
            old
        } else if self.dvis(old) != self.dvis(new) {
            let (old_vis, vis) = (self.dvis(old), self.dvis(new));
            if self.greater_than(vis, old_vis) {
                self.decls[old as usize].vis_max = Some(new);
            } else {
                let old_min = self.dmin_vis(old);
                if old_min != vis && self.greater_than(old_min, vis) { self.decls[old as usize].vis_min = Some(new); }
            }
            old
        } else if self.is_ambiguity_recursive(new) && !self.is_ambiguity_recursive(old) {
            self.decls[old as usize].ambiguity = Some((new, true));
            old
        } else {
            old
        }
    }

    fn resolution_index(&mut self, key: (u32, Sym, usize)) -> usize {
        *self.res.entry(key).or_insert_with(|| {
            self.order.entry(key.0).or_default().push((key.1, key.2));
            self.resolutions.push(NameRes::default());
            self.resolutions.len() - 1
        })
    }

    fn plant_initial(&mut self, m: u32, name: Sym, ns: usize, decl: DeclId, expanded: bool) {
        if expanded {
            let _ = self.try_plant(m, name, ns, decl);
        } else {
            // Initial declarations are non-globs and propagation starts after init(false).
            let idx = self.resolution_index((m, name, ns));
            self.resolutions[idx].non_glob.get_or_insert(decl);
        }
    }

    /// `update_local_resolution`: `f` changes the resolution; a new or changed determined declaration
    /// is defined in the module's glob importers.
    fn update_local_resolution<T>(&mut self, module: u32, name: Sym, ns: usize, f: impl FnOnce(&mut Self, &mut NameRes) -> T) -> T {
        let key = (module, name, ns);
        // (taken out while `f` runs: none of them reads the resolutions)
        let idx = self.resolution_index(key);
        let mut r = std::mem::take(&mut self.resolutions[idx]);
        let old_decl = r.determined_decl();
        let old_vis = old_decl.map(|d| self.dvis(d));
        let t = f(self, &mut r);
        let new_decl = r.determined_decl();
        self.resolutions[idx] = r;
        let Some(importers) = self.glob_importers.get(&module) else { return t };
        let binding = match new_decl {
            Some(b) if old_decl != Some(b) || old_vis != Some(self.dvis(b)) => b,
            _ => return t,
        };
        if !self.propagating.insert(module) { return t; }
        let importers = importers.clone();
        for imp in importers {
            let scope = self.imps[imp as usize].module;
            if self.accessible(self.dvis(binding), scope) {
                let d = self.new_import_decl(binding, imp);
                let _ = self.try_plant(scope, name, ns, d);
            }
        }
        self.propagating.remove(&module);
        t
    }

    /// `try_plant_decl_into_local_module`; the module is the declaration's parent.
    fn try_plant(&mut self, module: u32, name: Sym, ns: usize, decl: DeclId) -> Result<(), DeclId> {
        let is_glob = self.is_glob_decl(decl);
        let is_err = self.dres(decl).is_none();
        self.update_local_resolution(module, name, ns, |this, r| {
            // error recovery does not override a real declaration
            if is_err {
                if let Some(old) = r.best_decl() {
                    if this.dres(old).is_some() { return Ok(()); }
                }
            }
            if is_glob {
                r.glob = Some(match r.glob {
                    Some(old) => this.select_glob_decl(old, decl),
                    None => decl,
                });
                Ok(())
            } else {
                match r.non_glob {
                    Some(old) => Err(old),
                    None => { r.non_glob = Some(decl); Ok(()) }
                }
            }
        })
    }

    // ------------------------------------------------------------------ initial state

    fn exp_of(&self, def: DefId) -> u32 {
        let d = self.p.def(def);
        if d.item.0 == u32::MAX { return 0; }
        match self.p.files.get(d.file as usize).and_then(|f| f.ast.items.get(d.item.0 as usize).map(|it| (f, it))) {
            Some((f, it)) => {
                let id = f.expansion_region_id(it.lo);
                if id != 0 { return id; }
                // an item with a `#[derive]` is output by the derive's expansion: it exists once
                // that has run
                let derived = f.ast.list(it.attrs).iter().any(|a| a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "derive");
                if derived { 1 } else { 0 }
            }
            None => 0,
        }
    }

    /// Defines the items and imports written in the source (`expanded` false) or produced by macro
    /// expansion (true). rustc expands macros while imports resolve: what an expansion makes is not
    /// there while the written imports resolve, and a module that has such output has "unexpanded
    /// invocations" until then.
    fn init(&mut self, expanded: bool) {
        let p = self.p;
        // (a resolution per item name of the checked modules at least: room for them up front)
        if !expanded {
            let names: usize = self.local_mods.iter().map(|&m| { let md = &p.mods[m as usize]; md.types.len() + md.values.len() + md.macros().len() }).sum();
            self.res.reserve(names);
            self.resolutions.reserve(names);
        }
        // items
        for mi in 0..self.local_mods.len() {
            let m = self.local_mods[mi];
            let md = &p.mods[m as usize];
            for ns in 0..2 {
                let tbl = if ns == 0 { &md.types } else { &md.values };
                let mut names: Vec<(Sym, DefId)> = tbl.iter().map(|(n, d)| (*n, *d)).collect();
                names.sort_unstable();
                for (name, d) in names {
                    if md.has_import_pub(&(name, ns_type(ns))) { continue; }
                    let vis = p.precise_vis(m, name, ns_type(ns), d);
                    let exp = self.exp_of(d);
                    if (exp != 0) != expanded {
                        if exp != 0 { self.unexpanded.insert(m); }
                        continue;
                    }
                    let decl = self.alloc(Decl { def: Some(d), import: None, ambiguity: None, vis, vis_max: None, vis_min: None, exp });
                    self.plant_initial(m, name, ns, decl, expanded);
                }
            }
            // the macro namespace: a `#[macro_export]` macro_rules! is a binding of its crate root
            let mut names: Vec<(Sym, DefId)> = md.macros().iter().map(|(n, d)| (*n, *d)).collect();
            names.sort_unstable();
            for (name, d) in names {
                let exp = self.exp_of(d);
                if (exp != 0) != expanded {
                    if exp != 0 { self.unexpanded.insert(m); }
                    continue;
                }
                let decl = self.alloc(Decl { def: Some(d), import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp });
                self.plant_initial(m, name, 2, decl, expanded);
            }
        }
        // imports
        for j in 0..self.local_imports.len() {
            let pi = self.local_imports[j];
            let im = &p.imports[pi];
            if im.bound & BOUND_PREFIX_ONLY != 0 { continue; }
            let module = im.module;
            let edition = self.edition_of(module);
            let (vis, exp) = self.import_vis_exp(im);
            if (exp != 0) != expanded {
                if exp != 0 { self.unexpanded.insert(module); }
                continue;
            }
            if im.ext {
                // `extern crate`: planted resolved
                let Some(bind) = im.bind else { continue };
                if p.syms.str(bind) == "_" { continue; }
                let Some(&(kind, name)) = im.segs.last() else { continue };
                let krate = if kind == SegKind::Crate {
                    Some(p.mods[module as usize].krate)
                } else {
                    let cur_krate = p.mods[module as usize].krate;
                    p.crates[cur_krate as usize].deps.iter().find(|x| x.0 == name).map(|x| x.1)
                        .or_else(|| p.syms.str(name).strip_prefix("__relax_crate_").and_then(|cn| p.dollar_crate(cur_krate, cn)))
                };
                let Some(c) = krate else { continue };
                let root = p.mods[p.crates[c as usize].root_mod as usize].def;
                let src = self.alloc(Decl { def: Some(root), import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp: 0 });
                let idx = self.imps.len() as u32;
                self.imps.push(SImp { pi, module, vis, exp, kind: IK::Single { source: name, target: bind, decls: [Pend::Ready(None), Pend::Ready(None), Pend::Ready(None)] }, path: Vec::new(), global: false, imported: None, edition });
                let d = self.new_import_decl(src, idx);
                self.plant_initial(module, bind, 0, d, expanded);
                if let IK::Single { decls, .. } = &mut self.imps[idx as usize].kind { decls[0] = Pend::Ready(Some(d)); }
                if module == p.crates[p.mods[module as usize].krate as usize].root_mod {
                    self.extern_items.entry((p.mods[module as usize].krate, bind)).or_insert(d);
                }
                continue;
            }
            let mut path: Vec<(SegKind, Sym)> = im.segs.clone();
            // 2015 `use` paths are crate-relative: an implicit `::` before the first name
            let global = im.global || (edition < 2018 && (im.segs.first().map_or(im.glob, |s| s.0 == SegKind::Ident)));
            if im.glob {
                let idx = self.imps.len() as u32;
                self.imps.push(SImp { pi, module, vis, exp, kind: IK::Glob { max_vis: None }, path, global, imported: None, edition });
                self.all_globs.entry(module).or_default().push(idx);
                self.indeterminate.push(idx);
                continue;
            }
            let Some(target) = im.bind else { continue };
            let Some(&(lk, last)) = path.last() else { continue };
            let mut type_only = im.bound & BOUND_SELF_ONLY != 0;
            let source;
            if lk != SegKind::Ident && (path.len() == 1 || lk != SegKind::SelfValue) {
                // `use crate as c;` / `use self as s;` / `use super as p;`: a module, resolved at once
                if let Some(def) = p.resolve_mod_path(module, im.global, &im.segs, edition < 2018, true) {
                    if p.def(def).kind == DefKind::Mod {
                        let src = self.alloc(Decl { def: Some(def), import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp: 0 });
                        let idx = self.imps.len() as u32;
                        self.imps.push(SImp { pi, module, vis, exp, kind: IK::Single { source: last, target, decls: [Pend::Ready(None), Pend::Ready(None), Pend::Ready(None)] }, path: Vec::new(), global: false, imported: None, edition });
                        let d = self.new_import_decl(src, idx);
                        if p.syms.str(target) != "_" { self.plant_initial(module, target, 0, d, expanded); }
                        if let IK::Single { decls, .. } = &mut self.imps[idx as usize].kind { decls[0] = Pend::Ready(Some(d)); }
                    }
                }
                continue;
            }
            if lk == SegKind::SelfValue {
                // `use a::{self}` is `use a` of the type namespace
                if path.len() < 2 { continue; }
                path.pop();
                let (k2, s2) = path.pop().unwrap();
                if k2 != SegKind::Ident { continue; }
                source = s2;
                type_only = true;
            } else if lk != SegKind::Ident {
                continue;
            } else {
                path.pop();
                source = last;
            }
            let idx = self.imps.len() as u32;
            let decls = [Pend::Pending, if type_only { Pend::Ready(None) } else { Pend::Pending }, if type_only { Pend::Ready(None) } else { Pend::Pending }];
            self.imps.push(SImp { pi, module, vis, exp, kind: IK::Single { source, target, decls }, path, global, imported: None, edition });
            if p.syms.str(target) != "_" {
                for ns in 0..3 {
                    if type_only && ns != 0 { continue; }
                    let key = (module, target, ns);
                    let ri = self.resolution_index(key);
                    self.resolutions[ri].single_imports.push(idx);
                }
            }
            self.indeterminate.push(idx);
        }
    }

    /// The visibility and expansion of the `use` item an import came from.
    fn import_vis_exp(&self, im: &Import) -> (BindVis, u32) {
        let p = self.p;
        (p.import_vis(im), p.files.get(im.file as usize).map_or(0, |f| f.expansion_region_id(im.pos)))
    }

    // ------------------------------------------------------------------ globs of unchecked modules

    fn external_glob_decls(&mut self, m: u32) -> std::rc::Rc<Vec<(Sym, usize, DeclId)>> {
        if let Some(decls) = self.glob_decls.get(&m) { return decls.clone(); }
        self.build_ext_table(m);
        let table = self.ext_tables[&m].clone();
        let mut decls = Vec::with_capacity(table.flat_items.len() + table.flat_macros.len());
        for entry in &table.flat_items {
            let ns = usize::from(!entry.ns_type);
            let d = self.external_binding(m, entry.name, ns, entry.def, entry.vis, entry.amb);
            decls.push((entry.name, ns, d));
        }
        for &(name, def) in &table.flat_macros {
            let d = self.external_binding(m, name, 2, def, None, false);
            decls.push((name, 2, d));
        }
        // The registry and synthetic identities belong to the current macro world. Resolve
        // its candidates once per replay; the immutable table contains only program identities.
        let mut candidates = table.macro_candidates.clone();
        for set in [StdMacros::Core, StdMacros::Std, StdMacros::Alloc] {
            if table.std_candidates & (1 << (set as u8)) != 0 {
                candidates.extend(set.names().iter().filter_map(|s| self.p.syms.get(s)));
            }
        }
        let procs = self.proc_names.get_or_init(|| ProcNames::new(self.p, crate::macro_reg::proc_macro_names()));
        if !procs.symbols.is_empty() {
            let reach = self.ext_procs(m);
            candidates.extend(self.proc_names.get().unwrap().symbols.iter().copied().filter(|&s| reach.contains(self.p.syms.str(s))));
        }
        let mut seen = crate::fxhash::HashSet::default();
        for name in candidates {
            if self.p.mods[m as usize].macros().contains_key(&name) || !seen.insert(name) { continue; }
            if let Some(d) = self.ext_decl(m, name, 2) { decls.push((name, 2, d)); }
        }
        let decls = std::rc::Rc::new(decls);
        self.glob_decls.insert(m, decls.clone());
        decls
    }

    fn external_binding(&mut self, m: u32, name: Sym, ns: usize, def: DefId, vis: BindVis, amb: bool) -> DeclId {
        if let Some(Some(id)) = self.ext_decls.get(&(m, name, ns)) { return *id; }
        let id = self.alloc(Decl { def: Some(def), import: None, ambiguity: amb.then_some((self.dummy, true)),
            vis, vis_max: None, vis_min: None, exp: 0 });
        self.ext_decls.insert((m, name, ns), Some(id));
        id
    }

    // ------------------------------------------------------------------ scopes

    fn no_implicit_prelude(&mut self, m: u32) -> bool {
        if let Some(&r) = self.no_prelude.get(&m) { return r; }
        let p = self.p;
        let md = &p.mods[m as usize];
        let mut r = false;
        let has = |f: &ParsedFile, attrs: &[Attr]| attrs.iter().any(|a| a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "no_implicit_prelude");
        if let Some(f) = p.files.get(md.file as usize) {
            let def = p.def(md.def);
            if def.kind == DefKind::Mod && def.sub == m {
                if def.item.0 != u32::MAX && def.file == md.file {
                    // the module's own item (inline `mod`), or a file module declared elsewhere
                    if let Some(it) = f.ast.items.get(def.item.0 as usize) { r = has(f, f.ast.list(it.attrs)); }
                }
                if !r { r = has(f, &f.ast.root_attrs.iter().copied().filter(|a| a.inner).collect::<Vec<_>>()) && md.parent_mod.is_none() && md.lexical_parent.is_none(); }
            }
        }
        if !r {
            if let Some(par) = md.lexical_parent.or(md.parent_mod) { r = self.no_implicit_prelude(par); }
        }
        self.no_prelude.insert(m, r);
        r
    }

    fn scope_ns_of(set: ScopeSet) -> usize {
        match set { ScopeSet::All(ns) | ScopeSet::Module(ns, _) | ScopeSet::ModuleAndExternPrelude(ns, _) => ns, ScopeSet::ExternPrelude => 0 }
    }

    fn resolve_ident_in_scope_set(&mut self, name: Sym, set: ScopeSet, ps: Ps, fin: Option<Fin>, ign_decl: Option<DeclId>, ign_imp: Option<u32>) -> Result<DeclId, Det> {
        let ns = Self::scope_ns_of(set);
        let module_only = matches!(set, ScopeSet::Module(..));
        let module_and_ext = matches!(set, ScopeSet::ModuleAndExternPrelude(..));
        let ext_only = matches!(set, ScopeSet::ExternPrelude);
        let module = match set { ScopeSet::Module(_, m) | ScopeSet::ModuleAndExternPrelude(_, m) => m, _ => ps.module };
        let mut scope = if module_only || module_and_ext { Scope::NonGlobs(module) } else if ext_only { Scope::ExternItems } else { Scope::NonGlobs(module) };
        let mut use_prelude = !self.no_implicit_prelude(module);
        let mut innermost: Vec<(DeclId, Scope)> = Vec::new();
        let mut determinacy = Determined;
        let mut cur_module = module;
        loop {
            let visit = match scope {
                Scope::NonGlobs(_) | Scope::Globs(_) => true,
                Scope::ExternItems | Scope::ExternFlags => use_prelude || module_and_ext || ext_only,
                // (the macro namespace looks there under #![no_implicit_prelude] too: built-in macros stay)
                Scope::StdPrelude => use_prelude || ns == 2,
                Scope::Builtin => true,
            };
            if visit {
                let r = match self.resolve_ident_in_scope(name, ns, scope, use_prelude, set, ps, if innermost.is_empty() { fin } else { None }, ign_decl, ign_imp) {
                    Ok(d) => Ok(d),
                    Err(Ctl::Break(det)) if innermost.is_empty() => return Err(det),
                    Err(c) => Err(match c { Ctl::Break(d) | Ctl::Continue(d) => d }),
                };
                match r {
                    Ok(decl) => {
                        let imp = match fin {
                            None => return Ok(decl),
                            Some(f) => f.imp,
                        };
                        self.maybe_push_glob_vs_glob_vis_ambiguity(name, decl, imp);
                        if let Some(&(innermost_decl, _)) = innermost.first() {
                            if self.maybe_push_ambiguity(name, ns, set, ps, decl, scope, &innermost, imp) {
                                return Ok(innermost_decl);
                            }
                        }
                        innermost.push((decl, scope));
                    }
                    Err(Determined) => {}
                    Err(Undetermined) => determinacy = Undetermined,
                }
            }
            scope = match scope {
                Scope::NonGlobs(m) => Scope::Globs(m),
                Scope::Globs(_) if module_only => break,
                Scope::Globs(_) if module_and_ext => if ns == 0 { Scope::ExternItems } else { break },
                Scope::Globs(m) => {
                    use_prelude = !self.no_implicit_prelude(m);
                    cur_module = m;
                    match self.p.mods[m as usize].lexical_parent {
                        Some(par) => Scope::NonGlobs(par),
                        None => if ns == 0 { Scope::ExternItems } else { Scope::StdPrelude },
                    }
                }
                Scope::ExternItems => Scope::ExternFlags,
                Scope::ExternFlags if module_and_ext || ext_only => break,
                Scope::ExternFlags => Scope::StdPrelude,
                Scope::StdPrelude => if ns == 0 { Scope::Builtin } else { break },
                Scope::Builtin => break,
            };
        }
        let _ = cur_module;
        match innermost.first() {
            Some(&(d, _)) => Ok(d),
            None => Err(determinacy),
        }
    }

    fn resolve_ident_in_scope(&mut self, name: Sym, ns: usize, scope: Scope, use_prelude: bool, set: ScopeSet, ps: Ps, fin: Option<Fin>, ign_decl: Option<DeclId>, ign_imp: Option<u32>) -> Result<DeclId, Ctl> {
        let restricted = if matches!(set, ScopeSet::Module(..)) { Shadowing::Unrestricted } else { Shadowing::Restricted };
        match scope {
            Scope::NonGlobs(m) => {
                let aps = if matches!(set, ScopeSet::Module(..) | ScopeSet::ModuleAndExternPrelude(..)) { ps } else { Ps { module: m, exp: ps.exp } };
                if !self.local(m) {
                    return match self.ext_decl(m, name, ns) {
                        Some(d) if Some(d) != ign_decl => if self.accessible(self.dvis(d), aps.module) {
                            // (finalizing: a use of an extern module's ambiguous child)
                            if fin.is_some() { self.record_use(name, d); }
                            Ok(d)
                        } else { Err(Ctl::Break(Determined)) },
                        _ => Err(Ctl::Continue(Determined)),
                    };
                }
                self.lookup_non_globs(m, name, ns, aps, restricted, fin, ign_decl, ign_imp)
            }
            Scope::Globs(m) => {
                if !self.local(m) { return Err(Ctl::Continue(Determined)); }
                let aps = if matches!(set, ScopeSet::Module(..) | ScopeSet::ModuleAndExternPrelude(..)) { ps } else { Ps { module: m, exp: ps.exp } };
                self.lookup_globs(m, name, ns, aps, restricted, fin, ign_decl, ign_imp)
            }
            Scope::ExternItems => {
                let krate = self.p.mods[ps.module as usize].krate;
                match self.extern_items.get(&(krate, name)) {
                    Some(&d) => Ok(d),
                    None => Err(Ctl::Continue(Determined)),
                }
            }
            Scope::ExternFlags => {
                let krate = self.p.mods[ps.module as usize].krate;
                let found = self.p.crates[krate as usize].deps.iter().find(|x| x.0 == name).map(|x| x.1)
                    .or_else(|| self.p.syms.str(name).strip_prefix("__relax_crate_").and_then(|cn| self.p.dollar_crate(krate, cn)));
                match found {
                    Some(c) => {
                        let root = self.p.mods[self.p.crates[c as usize].root_mod as usize].def;
                        let d = self.alloc(Decl { def: Some(root), import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp: 0 });
                        Ok(d)
                    }
                    None => Err(Ctl::Continue(Determined)),
                }
            }
            Scope::StdPrelude if ns == 2 => {
                let _ = use_prelude;
                match self.macro_prelude(ps.module, name) {
                    Some(d) if Some(d) != ign_decl => Ok(d),
                    _ => Err(Ctl::Continue(Determined)),
                }
            }
            Scope::StdPrelude => {
                let _ = use_prelude;
                if let Some(pm) = self.p.edition_prelude(ps.module) {
                    if let Some(d) = self.ext_decl(pm, name, ns) {
                        if Some(d) != ign_decl { return Ok(d); }
                    }
                }
                Err(Ctl::Continue(Determined))
            }
            Scope::Builtin => {
                if let Some((def, _)) = self.p.primitive(name) {
                    let d = self.alloc(Decl { def: Some(def), import: None, ambiguity: None, vis: None, vis_max: None, vis_min: None, exp: 0 });
                    return Ok(d);
                }
                Err(Ctl::Continue(Determined))
            }
        }
    }

    fn lookup_non_globs(&mut self, m: u32, name: Sym, ns: usize, ps: Ps, shadowing: Shadowing, fin: Option<Fin>, ign_decl: Option<DeclId>, ign_imp: Option<u32>) -> Result<DeclId, Ctl> {
        let key = (m, name, ns);
        if self.busy.contains(&key) { return Err(Ctl::Continue(Determined)); }
        let r = self.res.get(&key).map(|&i| self.resolutions[i].clone()).unwrap_or_default();
        let binding = r.non_glob.filter(|b| Some(*b) != ign_decl);
        if let Some(f) = fin {
            return self.finalize_module_binding(name, binding, ps, f, shadowing);
        }
        if let Some(b) = binding {
            return if self.accessible(self.dvis(b), ps.module) { Ok(b) } else { Err(Ctl::Break(Determined)) };
        }
        self.busy.insert(key);
        let blocked = self.single_import_can_define_name(&r, None, ns, ign_imp, ign_decl, ps);
        self.busy.remove(&key);
        if blocked { return Err(Ctl::Break(Undetermined)); }
        // an unexpanded macro may still define the name
        if self.unexpanded.contains(&m) { return Err(Ctl::Continue(Undetermined)); }
        Err(Ctl::Continue(Determined))
    }

    fn lookup_globs(&mut self, m: u32, name: Sym, ns: usize, ps: Ps, shadowing: Shadowing, fin: Option<Fin>, ign_decl: Option<DeclId>, ign_imp: Option<u32>) -> Result<DeclId, Ctl> {
        let key = (m, name, ns);
        if self.busy.contains(&key) { return Err(Ctl::Continue(Determined)); }
        let r = self.res.get(&key).map(|&i| self.resolutions[i].clone()).unwrap_or_default();
        let binding = r.glob.filter(|b| Some(*b) != ign_decl);
        if let Some(f) = fin {
            return self.finalize_module_binding(name, binding, ps, f, shadowing);
        }
        self.busy.insert(key);
        let blocked = self.single_import_can_define_name(&r, binding, ns, ign_imp, ign_decl, ps);
        if blocked {
            self.busy.remove(&key);
            return Err(Ctl::Break(Undetermined));
        }
        if let Some(b) = binding {
            self.busy.remove(&key);
            return if self.decl_determined(b) || shadowing == Shadowing::Restricted {
                if self.accessible(self.dvis(b), ps.module) { Ok(b) } else { Err(Ctl::Break(Determined)) }
            } else {
                Err(Ctl::Break(Undetermined))
            };
        }
        if self.unexpanded.contains(&m) {
            self.busy.remove(&key);
            return Err(Ctl::Continue(Undetermined));
        }
        let globs = self.all_globs.get(&m).cloned().unwrap_or_default();
        for g in globs {
            if ign_imp == Some(g) { continue; }
            let gv = self.imps[g as usize].vis;
            if !self.accessible(gv, ps.module) { continue; }
            let target = match self.imps[g as usize].imported {
                Some(MoU::Module(t)) => t,
                Some(_) => continue,
                None => { self.busy.remove(&key); return Err(Ctl::Continue(Undetermined)); }
            };
            let result = self.resolve_ident_in_scope_set(name, ScopeSet::Module(ns, target), ps, None, ign_decl, None);
            match result {
                Err(Determined) => continue,
                Ok(b) if !self.accessible(self.dvis(b), self.imps[g as usize].module) => continue,
                Ok(_) | Err(Undetermined) => { self.busy.remove(&key); return Err(Ctl::Continue(Undetermined)); }
            }
        }
        self.busy.remove(&key);
        Err(Ctl::Continue(Determined))
    }

    /// `DeclData::determined`: a glob declaration of a module with unexpanded macros may still be
    /// shadowed.
    fn decl_determined(&self, d: DeclId) -> bool {
        match self.decls[d as usize].import {
            Some((i, src)) if matches!(self.imps[i as usize].kind, IK::Glob { .. }) => {
                !self.unexpanded.contains(&self.imps[i as usize].module) && self.decl_determined(src)
            }
            _ => true,
        }
    }

    fn finalize_module_binding(&mut self, name: Sym, binding: Option<DeclId>, ps: Ps, fin: Fin, _shadowing: Shadowing) -> Result<DeclId, Ctl> {
        let Some(b) = binding else { return Err(Ctl::Continue(Determined)) };
        if !self.accessible(self.dvis(b), ps.module) {
            if fin.report_private {
                self.privacy_errors += 1;
                if self.dres(b).is_some() { self.priv_list.push((self.cur_imp, name, b)); }
            } else {
                return Err(Ctl::Break(Determined));
            }
        }
        self.record_use(name, b);
        Ok(b)
    }

    /// The crate of the module an import declaration is in (None: a definition's declaration).
    fn import_crate(&self, d: DeclId) -> Option<u32> {
        self.decls[d as usize].import.map(|(i, _)| self.p.mods[self.imps[i as usize].module as usize].krate)
    }

    /// `record_use`'s walk down a declaration's import chain (rustc_resolve lib.rs): the ambiguity of
    /// each declaration on it, as its `warning` (None: an error). `krate`: the crate of the use. To it
    /// another crate's declaration is an extern one, which holds the first ambiguity of its chain
    /// (metadata's ambiguous children, imports.rs `finalize_resolutions_in`), always as the lint.
    fn chain_ambiguities(&self, used: DeclId, krate: Option<u32>) -> Vec<Option<Warn>> {
        let mut out = Vec::new();
        let mut cur = used;
        loop {
            if krate.is_some() && self.import_crate(cur).is_some_and(|k| Some(k) != krate) {
                if self.is_ambiguity_recursive(cur) { out.push(Some(Warn::Glob)); }
                break;
            }
            if let Some((_, w)) = self.decls[cur as usize].ambiguity { out.push(if w { Some(Warn::Glob) } else { None }); }
            match self.decls[cur as usize].import {
                Some((_, src)) => cur = src,
                None => break,
            }
        }
        out
    }

    fn record_use(&mut self, name: Sym, used: DeclId) {
        let krate = self.imps.get(self.cur_imp as usize).map(|im| self.p.mods[im.module as usize].krate);
        for w in self.chain_ambiguities(used, krate) { self.push_amb(name, w); }
    }

    fn push_amb(&mut self, name: Sym, warning: Option<Warn>) {
        let imp = self.cur_imp;
        if self.amb.iter().any(|e| e.name == name && e.imp == imp && e.warning == warning) { return; }
        self.amb.push(AmbErr { name, imp, warning });
    }

    fn single_import_can_define_name(&mut self, r: &NameRes, binding: Option<DeclId>, ns: usize, ign_imp: Option<u32>, ign_decl: Option<DeclId>, ps: Ps) -> bool {
        for &si in &r.single_imports {
            if let Some(nd) = r.non_glob {
                if let Some((i, _)) = self.decls[nd as usize].import { if i == si { continue; } }
            }
            if ign_imp == Some(si) { continue; }
            if !self.accessible(self.imps[si as usize].vis, ps.module) { continue; }
            if let Some(ig) = ign_decl {
                if let Some((i, _)) = self.decls[ig as usize].import { if i == si { continue; } }
            }
            let Some(module) = self.imps[si as usize].imported else { return true };
            let (source, target, decls) = match &self.imps[si as usize].kind {
                IK::Single { source, target, decls } => (*source, *target, *decls),
                _ => unreachable!(),
            };
            if source != target {
                if decls.iter().all(|d| d.decl().is_none()) { return true; }
                else if decls[ns].decl().is_none() && binding.is_some() { return true; }
            }
            let sps = Ps { module: self.imps[si as usize].module, exp: self.imps[si as usize].exp };
            match self.resolve_ident_in_module(module, source, ns, sps, None, ign_decl, None) {
                Err(Determined) => continue,
                Ok(b) if !self.accessible(self.dvis(b), self.imps[si as usize].module) => continue,
                Ok(_) | Err(Undetermined) => return true,
            }
        }
        false
    }

    fn maybe_push_glob_vs_glob_vis_ambiguity(&mut self, name: Sym, decl: DeclId, imp: Option<Summ>) {
        let Some(s) = imp else { return };
        let vis1 = self.import_decl_vis_summ(decl, s, false);
        let vis2 = self.import_decl_vis_summ(decl, s, true);
        if vis1 != vis2 { self.push_amb(name, Some(Warn::Vis)); }
    }

    fn import_decl_vis_summ(&self, decl: DeclId, s: Summ, min: bool) -> BindVis {
        let decl_vis = if min { self.dmin_vis(decl) } else { self.dvis(decl) };
        let ord = self.vis_cmp(decl_vis, s.vis);
        let hack = s.is_single && s.vis.is_none() && self.is_extern_crate_import(decl);
        if ord == Some(Ordering::Less) && self.accessible(decl_vis, s.npm) && !hack { decl_vis } else { s.vis }
    }

    fn maybe_push_ambiguity(&mut self, name: Sym, ns: usize, set: ScopeSet, ps: Ps, decl: DeclId, scope: Scope, innermost: &[(DeclId, Scope)], imp: Option<Summ>) -> bool {
        let (innermost_decl, innermost_scope) = innermost[0];
        let (res, innermost_res) = (self.dres(decl), self.dres(innermost_decl));
        let ambig_vis = if res != innermost_res {
            None
        } else if let Some(s) = imp {
            let (v1, v2) = (self.import_decl_vis_summ(decl, s, false), self.import_decl_vis_summ(innermost_decl, s, false));
            if v1 != v2 { Some((v1, v2)) } else { return false }
        } else {
            return false;
        };
        let module_only = matches!(set, ScopeSet::Module(..));
        let in_modules = |s: Scope| matches!(s, Scope::NonGlobs(_) | Scope::Globs(_));
        let kind = if self.decls[innermost_decl as usize].import.is_some() && self.is_glob_decl(innermost_decl) {
            Some("GlobVsOuter")
        } else if !module_only && self.may_appear_after(innermost_decl, ps.exp, decl) {
            Some("MoreExpandedVsOuter")
        } else if self.decls[innermost_decl as usize].exp != 0
            && (!module_only || ns == 2)
            && matches!((scope, innermost_scope), (Scope::Globs(a), Scope::NonGlobs(b)) if a == b)
        {
            Some("GlobVsExpanded")
        } else {
            None
        };
        let _ = in_modules;
        let Some(_kind) = kind else { return false };
        let hack_145575 = matches!(scope, Scope::ExternFlags)
            && innermost[1..].iter().any(|(b, s)| matches!(s, Scope::ExternItems) && *b != innermost_decl);
        let hack_149681 = match scope {
            Scope::Globs(m1) => innermost[1..].iter().any(|(_, s)| matches!(*s, Scope::NonGlobs(m2) if m1 == m2)),
            _ => false,
        };
        if hack_145575 || hack_149681 {
            self.hack_applied = true;
            return false;
        }
        let warning = if ambig_vis.is_some() { Some(Warn::Vis) } else { None };
        self.push_amb(name, warning);
        let _ = ps;
        true
    }

    /// `DeclData::may_appear_after`.
    fn may_appear_after(&self, this: DeclId, invoc_exp: u32, decl: DeclId) -> bool {
        let desc = |a: u32, b: u32| a == b || b == 0;
        let self_exp = self.decls[this as usize].exp;
        let other_exp = self.decls[decl as usize].exp;
        !(desc(other_exp, self_exp) || desc(invoc_exp, self_exp))
    }

    // ------------------------------------------------------------------ modules and paths

    fn module_of_def(&self, d: DefId) -> Option<MoU> {
        let def = self.p.def(d);
        match def.kind {
            DefKind::Mod => Some(MoU::Module(def.sub)),
            DefKind::Enum | DefKind::Trait => Some(MoU::Container(d)),
            _ => None,
        }
    }

    fn resolve_ident_in_module(&mut self, module: MoU, name: Sym, ns: usize, ps: Ps, fin: Option<Fin>, ign_decl: Option<DeclId>, ign_imp: Option<u32>) -> Result<DeclId, Det> {
        match module {
            MoU::Module(m) => self.resolve_ident_in_scope_set(name, ScopeSet::Module(ns, m), ps, fin, ign_decl, ign_imp),
            MoU::Container(c) => {
                match self.container_decl(c, name, ns) {
                    Some(d) => {
                        if let Some(f) = fin { self.record_use(name, d); let _ = f; }
                        Ok(d)
                    }
                    None => Err(Determined),
                }
            }
            MoU::ModuleAndExternPrelude(m) => self.resolve_ident_in_scope_set(name, ScopeSet::ModuleAndExternPrelude(ns, m), ps, fin, ign_decl, ign_imp),
            MoU::ExternPrelude => {
                if ns != 0 { Err(Determined) } else { self.resolve_ident_in_scope_set(name, ScopeSet::ExternPrelude, ps, fin, ign_decl, ign_imp) }
            }
            MoU::CurrentScope => self.resolve_ident_in_scope_set(name, ScopeSet::All(ns), ps, fin, ign_decl, ign_imp),
        }
    }

    fn resolve_path(&mut self, path: &[(SegKind, Sym)], global: bool, edition: u16, ps: Ps, fin: Option<Fin>, ign_decl: Option<DeclId>, ign_imp: Option<u32>) -> PathRes {
        let mut module: Option<MoU> = None;
        let mut allow_super = true;
        let root = self.root_of(ps.module);
        if global {
            module = Some(if edition >= 2018 { MoU::ExternPrelude } else { MoU::ModuleAndExternPrelude(root) });
        }
        let n = path.len();
        for (idx, &(kind, name)) in path.iter().enumerate() {
            let is_last = idx + 1 == n;
            allow_super &= matches!(kind, SegKind::SelfValue | SegKind::Super);
            match kind {
                SegKind::Super if allow_super => {
                    let cur = match module {
                        None => Some(self.p.mods[ps.module as usize].normal),
                        Some(MoU::Module(m)) => Some(m),
                        _ => None,
                    };
                    let par = cur.and_then(|m| self.p.mods[self.p.mods[m as usize].normal as usize].parent_mod).map(|pm| self.p.mods[pm as usize].normal);
                    match par {
                        Some(pm) => { module = Some(MoU::Module(pm)); continue; }
                        None => return PathRes::Failed(false),
                    }
                }
                SegKind::SelfValue if idx == 0 => {
                    module = Some(MoU::Module(self.p.mods[ps.module as usize].normal));
                    continue;
                }
                SegKind::Crate if idx == 0 => {
                    module = Some(MoU::Module(root));
                    continue;
                }
                SegKind::Ident => {}
                _ => return PathRes::Failed(false),
            }
            let _ = is_last;
            let binding = match module {
                Some(m) => self.resolve_ident_in_module(m, name, 0, ps, fin, ign_decl, ign_imp),
                None => self.resolve_ident_in_scope_set(name, ScopeSet::All(0), ps, fin, ign_decl, ign_imp),
            };
            match binding {
                Ok(b) => {
                    match self.dres(b) {
                        Some(d) => match self.module_of_def(d) {
                            Some(m) => module = Some(m),
                            None => return PathRes::Failed(is_last),
                        },
                        None => return PathRes::NonModule,
                    }
                }
                Err(Undetermined) if fin.is_none() => return PathRes::Indeterminate,
                Err(_) => return PathRes::Failed(is_last),
            }
        }
        PathRes::Module(match module {
            // (the bare 2015 root: `use *;`, `use ::{a, b};`)
            Some(MoU::ModuleAndExternPrelude(r)) if path.is_empty() => MoU::Module(r),
            Some(m) => m,
            None => MoU::CurrentScope,
        })
    }

    // ------------------------------------------------------------------ the fixed point

    fn ps_of(&self, i: u32) -> Ps { Ps { module: self.imps[i as usize].module, exp: self.imps[i as usize].exp } }

    fn resolve_imports(&mut self) {
        let mut prev = usize::MAX;
        let mut count = self.indeterminate.len() * 3;
        while count < prev {
            prev = count;
            count = 0;
            for i in std::mem::take(&mut self.indeterminate) {
                let c = self.resolve_import(i);
                count += c;
                if c == 0 { self.determined.push(i); } else { self.indeterminate.push(i); }
            }
        }
    }

    fn resolve_import(&mut self, i: u32) -> usize {
        let module = match self.imps[i as usize].imported {
            Some(m) => m,
            None => {
                let (path, global, edition) = (self.imps[i as usize].path.clone(), self.imps[i as usize].global, self.imps[i as usize].edition);
                let ps = self.ps_of(i);
                match self.resolve_path(&path, global, edition, ps, None, None, Some(i)) {
                    PathRes::Module(m) => m,
                    PathRes::Indeterminate => return 3,
                    PathRes::NonModule | PathRes::Failed(_) => return 0,
                }
            }
        };
        self.imps[i as usize].imported = Some(module);
        let (source, target, decls) = match &self.imps[i as usize].kind {
            IK::Single { source, target, decls } => (*source, *target, *decls),
            IK::Glob { .. } => { self.resolve_glob_import(i); return 0; }
        };
        let ps = self.ps_of(i);
        let mut count = 0;
        let mut out = decls;
        for ns in 0..3 {
            if decls[ns] != Pend::Pending { continue; }
            // (macro namespace: a single-name import in the current scope finds a `macro_rules!` of its
            // textual scope first -- rustc's MacroRules scopes come before the module scopes)
            let textual = if ns == 2 && module == MoU::CurrentScope { self.textual_macro_rules(i, source) } else { None };
            let r = match textual { Some(d) => Ok(d), None => self.resolve_ident_in_module(module, source, ns, ps, None, None, Some(i)) };
            out[ns] = match r {
                Ok(binding) => {
                    let d = self.new_import_decl(binding, i);
                    let m = ps.module;
                    if self.p.syms.str(target) != "_" { let _ = self.try_plant(m, target, ns, d); }
                    Pend::Ready(Some(d))
                }
                Err(Determined) => {
                    if self.p.syms.str(target) != "_" {
                        let m = ps.module;
                        self.update_local_resolution(m, target, ns, |_, r| { r.single_imports.retain(|&x| x != i); });
                    }
                    Pend::Ready(None)
                }
                Err(Undetermined) => { count += 1; Pend::Pending }
            };
        }
        if let IK::Single { decls, .. } = &mut self.imps[i as usize].kind { *decls = out; }
        count
    }

    fn resolve_glob_import(&mut self, i: u32) {
        let here = self.imps[i as usize].module;
        match self.imps[i as usize].imported {
            Some(MoU::Module(module)) if module != here => {
                if self.local(module) {
                    self.glob_importers.entry(module).or_default().push(i);
                    let keys = self.order.get(&module).cloned().unwrap_or_default();
                    for (name, ns) in keys {
                        let Some(binding) = self.res.get(&(module, name, ns)).and_then(|&idx| self.resolutions[idx].determined_decl()) else { continue };
                        self.plant_glob(i, here, name, ns, binding);
                    }
                } else {
                    for &(name, ns, binding) in self.external_glob_decls(module).iter() {
                        self.plant_glob(i, here, name, ns, binding);
                    }
                }
            }
            Some(MoU::Container(c)) => {
                let d = self.p.def(c);
                if d.kind == DefKind::Enum {
                    for &v in &self.p.variants[d.sub as usize] {
                        let name = self.p.def(v).name;
                        for ns in 0..2 {
                            if let Some(binding) = self.container_decl(c, name, ns) { self.plant_glob(i, here, name, ns, binding); }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn plant_glob(&mut self, i: u32, here: u32, name: Sym, ns: usize, binding: DeclId) {
        if !self.accessible(self.dvis(binding), here) { return; }
        let d = self.new_import_decl(binding, i);
        let _ = self.try_plant(here, name, ns, d);
    }

    // ------------------------------------------------------------------ finalization

    /// `chain_ambiguities` of every declaration, for a use in its own crate, summed up: 0 none, 1 one
    /// of them an error, 2 the lint. One pass: an import declaration's source was allocated before it.
    fn chain_summaries(&self) -> Vec<u8> {
        // (an ambiguity on the chain, one of them an error)
        let mut s: Vec<(bool, bool)> = Vec::with_capacity(self.decls.len());
        for (k, d) in self.decls.iter().enumerate() {
            let (amb, err) = d.ambiguity.map_or((false, false), |(_, w)| (true, !w));
            let (any, below) = match d.import {
                Some((_, src)) => {
                    let (a, e) = s[src as usize];
                    // another crate's declaration is an extern one here: its ambiguity is the lint
                    let cross = self.import_crate(src).is_some_and(|c| Some(c) != self.import_crate(k as DeclId));
                    (a, e && !cross)
                }
                None => (false, false),
            };
            s.push((amb || any, err || below));
        }
        s.into_iter().map(|(any, err)| if !any { 0 } else if err { 1 } else { 2 }).collect()
    }

    fn ambiguity_table(&self, chains: &[u8]) -> HashMap<(u32, Sym, bool), u8> {
        let mut t = HashMap::default();
        for (&(m, name, ns), &idx) in &self.res {
            let r = &self.resolutions[idx];
            if ns == 2 { continue; }
            // bits 0-1: what a use of the name finds (its own declaration's, an item's or a single
            // import's, when the module binds it so: a use goes down an import's chain to an
            // ambiguous declaration); bits 2-3: the glob declaration's; bit 4: an own declaration
            let glob = r.glob.map_or(0, |g| chains[g as usize]);
            if r.non_glob.is_none() && r.glob.is_none() { continue; }
            let found = r.non_glob.map_or(glob, |d| chains[d as usize]);
            if found != 0 || glob != 0 {
                t.insert((m, name, ns_type(ns)), found | (glob << 2) | if r.non_glob.is_some() { 16 } else { 0 });
            }
        }
        t
    }

    fn mac_res(&self, d: DeclId) -> Option<MacRes> {
        let def = self.dres(d)?;
        if def.0 < u32::MAX && ((u32::MAX - 1 - def.0) as usize) < self.synthetic_macros.len() {
            return Some(self.synthetic_macros[(u32::MAX - 1 - def.0) as usize]);
        }
        Some(MacRes::Def(def))
    }

    /// The macro namespace of the checked modules for the macro-call check (lint.rs `macro_call_ambiguities`).
    fn macro_table(&self, chains: &[u8]) -> HashMap<(u32, Sym), MacBinding> {
        let mut t = HashMap::default();
        for (&(m, name, ns), &idx) in &self.res {
            let r = &self.resolutions[idx];
            if ns != 2 { continue; }
            let glob_amb = r.glob.map_or(0, |g| chains[g as usize]);
            let b = MacBinding { non_glob: r.non_glob.and_then(|d| self.mac_res(d)), glob: r.glob.and_then(|d| self.mac_res(d)), glob_amb,
                non_glob_vis: r.non_glob.and_then(|d| self.decls[d as usize].vis), glob_vis: r.glob.and_then(|d| self.decls[d as usize].vis) };
            if b.non_glob.is_some() || b.glob.is_some() { t.insert((m, name), b); }
        }
        t
    }

    fn summ(&self, i: u32) -> Summ {
        let im = &self.imps[i as usize];
        Summ { vis: im.vis, npm: self.p.mods[im.module as usize].normal, is_single: matches!(im.kind, IK::Single { .. }) }
    }

    fn finalize_imports(&mut self) -> Vec<SimDiag> {
        let det = std::mem::take(&mut self.determined);
        let indet = std::mem::take(&mut self.indeterminate);
        for (is_indet, &i) in det.iter().map(|i| (false, i)).chain(indet.iter().map(|i| (true, i))) {
            self.cur_imp = i;
            self.finalize_import(i);
            self.import_dummy_binding(i, is_indet);
        }
        let mut out = Vec::new();
        let p = self.p;
        let at = |i: u32| { let im = &p.imports[self.imps[i as usize].pi]; (im.file, im.pos) };
        let mut seen = crate::fxhash::HashSet::default();
        for &i in &self.cannot_determine {
            if !seen.insert(i) { continue; }
            let (file, pos) = at(i);
            out.push(SimDiag { file, pos, kind: SimKind::Error, msg: "cannot determine resolution for the import".to_string() });
            // the resolver binds such an import only by forcing it (or after a forced one)
            let pim = &p.imports[self.imps[i as usize].pi];
            if pim.done && (pim.glob || pim.bound & (BOUND_TYPES | BOUND_VALUES) != 0) && pim.bound & BOUND_SETTLED == 0 {
                out.push(SimDiag { file, pos, kind: SimKind::Error, msg: "internal error: the import resolver determined an import rustc cannot determine".to_string() });
            }
        }
        // rustc throws the unresolved errors of the imports, and only when there are none the
        // indeterminate imports whose path has a `::`
        let text_of = |i: u32| {
            let pim = &p.imports[self.imps[i as usize].pi];
            let mut text = String::new();
            for (k, s) in &pim.segs {
                if !text.is_empty() { text.push_str("::"); }
                text.push_str(match k { SegKind::Crate => "crate", SegKind::SelfValue => "self", SegKind::Super => "super", _ => p.syms.str(*s) });
            }
            if pim.glob { text.push_str("::*"); }
            text
        };
        // (only an import Relax resolved is news: the others it reports itself)
        let news = |i: u32| { let pim = &p.imports[self.imps[i as usize].pi]; pim.done && (pim.glob || pim.bound & (BOUND_TYPES | BOUND_VALUES) != 0) };
        let mut unresolved: Vec<u32> = self.unresolved.iter().copied().filter(|&i| news(i)).collect();
        unresolved.dedup();
        if self.unresolved.is_empty() {
            for &i in &indet {
                if text_of(i).contains("::") { unresolved.push(i); }
            }
        }
        for i in unresolved {
            let pim = &p.imports[self.imps[i as usize].pi];
            out.push(SimDiag { file: pim.file, pos: pim.pos, kind: SimKind::Error, msg: format!("E0432: unresolved import `{}`", text_of(i)) });
        }
        let mut seen_priv = crate::fxhash::HashSet::default();
        for &(i, name, b) in &self.priv_list {
            let Some(def) = self.dres(b) else { continue };
            if !seen_priv.insert((i, name)) { continue; }
            let (file, pos) = at(i);
            let pe = PrivacyError { name, def, import: self.decls[b as usize].import.is_some(), ext: false, ambiguous: false, lint: false };
            out.push(SimDiag { file, pos, kind: SimKind::Error, msg: p.privacy_message(&pe) });
        }
        for e in &self.amb {
            let (file, pos) = at(e.imp);
            let n = p.syms.str(e.name);
            let (kind, msg) = match e.warning {
                None => (SimKind::Error, format!("E0659: `{n}` is ambiguous")),
                Some(Warn::Glob) => (SimKind::Lint("ambiguous_glob_imports"), format!("`{n}` is ambiguous")),
                Some(Warn::Vis) => (SimKind::Lint("ambiguous_import_visibilities"), format!("ambiguous import visibility")),
            };
            out.push(SimDiag { file, pos, kind, msg });
        }
        // the resolver against the replay: an import with no diagnostic, no name clash and no forced
        // binding binds, in each namespace it bound, the item rustc determines for it; another one
        // is a wrong binding of code rustc accepts
        let mut noisy: crate::fxhash::HashSet<u32> = self.cannot_determine.iter().chain(&self.unresolved).chain(&indet).copied().collect();
        noisy.extend(self.priv_list.iter().map(|&(i, _, _)| i));
        noisy.extend(self.amb.iter().map(|e| e.imp));
        for (i, im) in self.imps.iter().enumerate() {
            let IK::Single { decls, .. } = &im.kind else { continue };
            let pim = &p.imports[im.pi];
            let Some(bind) = pim.bind else { continue };
            if noisy.contains(&(i as u32)) || pim.bound & (CLASH_TYPES | CLASH_VALUES | BOUND_SETTLED) != 0 || p.syms.str(bind) == "_" { continue; }
            for (ns, bit) in [(0, BOUND_TYPES), (1, BOUND_VALUES)] {
                if pim.bound & bit == 0 { continue; }
                let Some(want) = decls[ns].decl().and_then(|d| self.dres(d)) else { continue };
                let md = &p.mods[pim.module as usize];
                let got = if ns == 0 { md.types.get(&bind) } else { md.values.get(&bind) }.copied();
                if got != Some(want) {
                    let got = got.map_or_else(|| "nothing".to_string(), |d| format!("`{}`", p.def_path(d)));
                    out.push(SimDiag { file: pim.file, pos: pim.pos, kind: SimKind::Error,
                        msg: format!("internal error: the import resolver bound `{}` to {got} where rustc binds `{}`", p.syms.str(bind), p.def_path(want)) });
                }
            }
        }
        out
    }

    fn finalize_import(&mut self, i: u32) {
        let (path, global, edition) = (self.imps[i as usize].path.clone(), self.imps[i as usize].global, self.imps[i as usize].edition);
        let ps = self.ps_of(i);
        let summ = self.summ(i);
        let ignore_decl = match &self.imps[i as usize].kind { IK::Single { decls, .. } => decls[0].decl(), _ => None };
        // (the path is resolved under a `Finalize` without the import's summary)
        let fin = Fin { imp: None, report_private: true };
        let path_res = self.resolve_path(&path, global, edition, ps, Some(fin), ignore_decl, Some(i));
        let module = match path_res {
            PathRes::Module(m) => {
                if self.imps[i as usize].imported.is_none() && self.privacy_errors == 0 { self.cannot_determine.push(i); }
                m
            }
            PathRes::Failed(true) => { self.unresolved.push(i); return; }
            PathRes::Failed(false) | PathRes::NonModule | PathRes::Indeterminate => return,
        };
        let (source, decls) = match &self.imps[i as usize].kind {
            IK::Single { source, decls, .. } => (*source, *decls),
            IK::Glob { .. } => return,
        };
        // `use a::{self}` has the source `self` in rustc, which names the module in the type namespace only
        let self_only = self.p.imports[self.imps[i as usize].pi].bound & BOUND_SELF_ONLY != 0;
        let mut all_ns_err = true;
        for ns in 0..3 {
            if self_only && ns != 0 { continue; }
            let fin = Fin { imp: Some(summ), report_private: false };
            let binding = self.resolve_ident_in_module(module, source, ns, ps, Some(fin), decls[ns].decl(), Some(i));
            if let Ok(b) = binding {
                if decls[ns].decl().is_some() { all_ns_err = false; }
                let has_ambiguity_error = self.amb.iter().any(|e| e.warning.is_none());
                if self.dres(b).is_none() || has_ambiguity_error { continue; }
                if decls[ns].decl().is_none() && self.privacy_errors == 0 { self.cannot_determine.push(i); }
            }
        }
        // the macro namespace: what the import found there (a textual `macro_rules!` included) counts
        // when it can see it
        if !self_only {
            if let Some((_, source_decl)) = decls[2].decl().and_then(|d| self.decls[d as usize].import) {
                if self.accessible(self.dvis(source_decl), ps.module) { all_ns_err = false; }
            }
        }
        if all_ns_err {
            let mut all_failed = true;
            for ns in 0..3 {
                if self_only && ns != 0 { continue; }
                let fin = Fin { imp: None, report_private: true };
                if self.resolve_ident_in_module(module, source, ns, ps, Some(fin), None, None).is_ok() { all_failed = false; }
            }
            if all_failed { self.unresolved.push(i); }
        }
    }

    fn import_dummy_binding(&mut self, i: u32, is_indeterminate: bool) {
        let (target, decls) = match &self.imps[i as usize].kind {
            IK::Single { target, decls, .. } => (*target, *decls),
            IK::Glob { .. } => return,
        };
        if !(is_indeterminate || decls.iter().all(|d| d.decl().is_none())) { return; }
        let dummy = self.dummy;
        let d = self.new_import_decl(dummy, i);
        let m = self.imps[i as usize].module;
        for ns in 0..3 {
            if self.p.syms.str(target) != "_" {
                let _ = self.try_plant(m, target, ns, d);
                self.update_local_resolution(m, target, ns, |_, r| { r.single_imports.retain(|&x| x != i); });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The diagnostics of the replay over a crate written in `source` (no std: nothing to import from it).
    fn replay(source: &str, edition: u16) -> Vec<(String, usize)> { replayed(source, edition).2 }

    /// A crate written in `source` (no std), its imports resolved and replayed: the program, the
    /// crate's root module and the replay's diagnostics.
    fn replayed(source: &str, edition: u16) -> (Program, u32, Vec<(String, usize)>) {
        replayed_with_dep(source, edition, None)
    }

    fn replayed_with_dep(source: &str, edition: u16, dep: Option<&str>) -> (Program, u32, Vec<(String, usize)>) {
        let sess = &std::sync::Arc::new(relax_session::Session::default());
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("relax-rsim-{}-{n}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let mut prog = Program::new(sess);
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let mut deps = Vec::new();
        if let Some(dep) = dep {
            let dep_path = path.with_extension("dep.rs");
            std::fs::write(&dep_path, dep).unwrap();
            let k = prog.load_crate("dep", dep_path.to_str().unwrap(), edition, cfg.clone(), vec![]).unwrap();
            std::fs::remove_file(dep_path).unwrap();
            deps.push((prog.crates[k as usize].name, k));
        }
        let k = prog.load_crate("rsim_test", path.to_str().unwrap(), edition, cfg, deps).unwrap();
        std::fs::remove_file(path).unwrap();
        prog.resolve_imports();
        let mut own = vec![false; prog.crates.len()];
        own[k as usize] = true;
        prog.own_crates = own.clone();
        prog.run_import_sim(&own);
        let diags = prog.sim_diags.take().unwrap();
        let diags = diags.into_iter().map(|d| (match d.kind { SimKind::Error => d.msg, SimKind::Lint(l) => format!("lint {l}: {}", d.msg) }, prog.files[d.file as usize].line_col(d.pos).0)).collect();
        let root = prog.crates[k as usize].root_mod;
        (prog, root, diags)
    }

    fn has(v: &[(String, usize)], text: &str, line: usize) -> bool { v.iter().any(|(m, l)| m.contains(text) && *l == line) }

    #[test]
    fn chk2_rsim_ext_table_cache_invalidation_on_dep_edit() {
        let (mut p, root, d) = replayed_with_dep("use dep::*; pub fn local() {}", 2021, Some("pub fn before() {}"));
        assert!(d.is_empty(), "{d:?}");
        let dep = p.crates[0].root_mod;
        let cached = p.rsim_ext_cache[&dep].clone();
        let own = p.own_crates.clone();
        let local = p.mods[root as usize].values[&p.syms.get("local").unwrap()];
        p.unbind_defs(&[local]);
        p.run_import_sim(&own);
        assert!(std::sync::Arc::ptr_eq(&cached, &p.rsim_ext_cache[&dep]), "leaf edit rebuilt the dependency");
        let before = p.syms.get("before").unwrap();
        let old = p.mods[dep as usize].values[&before];
        p.unbind_defs(&[old]);
        assert!(!p.rsim_ext_cache.contains_key(&dep));
        let pf = crate::parser::parse_owned(&p.session, b"pub fn after() {}".to_vec(), 2021).unwrap();
        p.add_generated_file("after.rs", pf, 0, dep).unwrap();
        p.run_import_sim(&own);
        let fresh = &p.rsim_ext_cache[&dep];
        assert!(!std::sync::Arc::ptr_eq(&cached, fresh));
        let after = p.syms.get("after").unwrap();
        assert!(fresh.values.contains_key(&after) && !fresh.values.contains_key(&before));
        assert!(p.lookup_in_module(root, after, false, &mut Vec::new()).is_some());
        assert!(p.lookup_in_module(root, before, false, &mut Vec::new()).is_none());
    }

    #[test]
    fn chk2_rsim_flat_ext_table_glob_ambiguity_parity() {
        let dep = "pub mod base { pub struct Same; pub(crate) struct Hidden; }
            pub mod left { pub use crate::base::*; pub fn clash() {} }
            pub mod right { pub(crate) use crate::base::*; pub fn clash() {} }
            pub mod a { pub use crate::left::*; pub use crate::b::*; }
            pub mod b { pub use crate::right::*; pub use crate::a::*; }
            #[macro_export] macro_rules! exported { () => {} }";
        let (mut p, root, _) = replayed_with_dep("use dep::a::*; use dep::*;", 2021, Some(dep));
        let own = p.own_crates.clone();
        p.crates[1].validate = true;
        let clash = p.syms.get("clash").unwrap();
        let same = p.syms.get("Same").unwrap();
        assert!(p.name_ambiguity(root, clash, false, false).unwrap().lint);
        assert!(p.lookup_in_module(root, same, true, &mut Vec::new()).is_some());
        assert!(p.name_ambiguity(root, same, true, false).is_none());
        for (&m, table) in &p.rsim_ext_cache {
            for e in &table.flat_items {
                let precise = p.lookup_in_module_vis(m, e.name, e.ns_type, &mut GlobQuery { precise: true, ..Default::default() });
                assert_eq!(precise, Some((e.def, e.vis)));
                assert_eq!(e.amb, p.glob_ambiguity(m, e.name, e.ns_type, m, false) != 0);
            }
        }
        let hidden = p.syms.get("Hidden").unwrap();
        assert!(p.lookup_in_module(root, hidden, true, &mut Vec::new()).is_none());
        let dep = p.crates[0].root_mod;
        let name = p.syms.intern("hosted_macro");
        let exported = p.syms.get("exported").unwrap();
        let mut sim = Sim::new(&p, &own);
        // Supply the host's resolved point binding and its module reach. A proc macro
        // has no AST definition in this module and must still be planted by the glob.
        sim.proc_names = ProcNames::new(&p, vec!["hosted_macro".into()]).into();
        sim.ext_procs.insert(dep, std::rc::Rc::new(["hosted_macro".to_string()].into_iter().collect()));
        let def = sim.synthetic_macro(MacRes::ProcMacro(0));
        sim.external_binding(dep, name, 2, def, None, false);
        sim.init(false);
        sim.resolve_imports();
        let macros = sim.macro_table(&sim.chain_summaries());
        assert_eq!(macros[&(root, name)].glob, Some(MacRes::ProcMacro(0)));
        assert!(matches!(macros[&(root, exported)].glob, Some(MacRes::Def(_))));
    }

    #[test]
    fn chk2_sparse_ambiguity_table_lexical_shadowing() {
        let (mut p, root, _) = replayed("mod a { pub fn f() {} } mod b { pub fn f() {} }
            use a::*; use b::*; fn run() { use crate::a::*; f(); }", 2021);
        p.crates[0].validate = true;
        let name = p.syms.get("f").unwrap();
        let block = *p.block_mods.values().next().unwrap();
        assert_eq!(p.mods[block as usize].lexical_parent, Some(root));
        for skip_direct in [false, true] {
            assert!(p.name_ambiguity(root, name, false, skip_direct).is_some());
            assert!(p.name_ambiguity(block, name, false, skip_direct).is_none());
        }
        let table = p.sim_ambiguity.as_ref().unwrap();
        assert!(!table.contains_key(&(block, name, false)));
        assert!(table.values().all(|v| v & 15 != 0));
    }

    #[test]
    fn chk2_rsim_textual_macro_rules_index_parity() {
        let (p, _, _) = replayed("mod a {} use a as first;
            macro_rules! pick { () => { 1 } } use a as middle;
            mod other { macro_rules! pick { () => { 2 } } use crate::a as nested; }
            macro_rules! pick { () => { 3 } } use a as last;", 2021);
        let name = p.syms.get("pick").unwrap();
        let own = p.own_crates.clone();
        let mut sim = Sim::new(&p, &own);
        sim.init(false);
        let mut answers = Vec::new();
        for i in 0..sim.imps.len() {
            let im = &p.imports[sim.imps[i].pi];
            let mut chain = Vec::new();
            let mut m = Some(im.module);
            while let Some(module) = m {
                let md = &p.mods[module as usize];
                chain.push(md.def);
                m = md.lexical_parent.or(md.parent_mod);
            }
            let expected = p.defs.iter().enumerate().filter(|(_, d)| d.kind == DefKind::MacroRules && d.name == name
                && d.file == im.file && chain.contains(&d.parent)).filter_map(|(id, d)| {
                    let pos = p.files[im.file as usize].ast.item(d.item).lo;
                    (pos < im.pos).then_some((pos, DefId(id as u32)))
                }).max_by_key(|e| e.0).map(|e| e.1);
            let actual = sim.textual_macro_rules(i as u32, name).and_then(|d| sim.dres(d));
            assert_eq!(actual, expected);
            answers.push(actual);
        }
        assert_eq!(answers.len(), 4);
        assert!(answers[0].is_none());
        assert_eq!(answers.iter().flatten().collect::<crate::fxhash::HashSet<_>>().len(), 3);
    }

    #[test]
    fn braced_variant_lives_only_in_type_namespace() {
        let a = "mod a { pub enum A { Same { x: u32 }, Empty {} } }";
        for (item, glob, value_path, type_conflict) in [
            ("pub const Same: u32 = 1;", "b::*", Some("rsim_test::b::Same"), false),
            ("pub static Same: u32 = 1;", "b::*", Some("rsim_test::b::Same"), false),
            ("pub enum B { Same }", "b::B::*", Some("rsim_test::b::B::Same"), true),
            ("pub struct Same(pub u32);", "b::*", Some("rsim_test::b::Same"), true),
            ("pub enum B { Same { y: u32 } }", "b::B::*", None, true),
        ] {
            let mut imports = vec![format!("use a::A::*; use {glob};"), format!("use {glob}; use a::A::*;")];
            if !type_conflict { imports.push("use a::A::Same; use b::Same;".to_string()); }
            for imports in imports {
                let src = format!("{a} mod b {{ {item} }} {imports}");
                let (mut p, m, diags) = replayed(&src, 2021);
                p.crates[p.mods[m as usize].krate as usize].validate = true;
                assert!(diags.is_empty() && p.errors.is_empty(), "{src}: {diags:?}, {:?}", p.errors);
                let same = p.syms.get("Same").unwrap();
                let value = p.lookup_in_scope(m, same, false).map(|d| p.def_path(d));
                assert_eq!(value.as_deref(), value_path, "{src}: value binding");
                assert!(p.name_ambiguity(m, same, false, false).is_none(), "{src}: ambiguous value");
                assert_eq!(p.name_ambiguity(m, same, true, false).is_some(), type_conflict, "{src}: type ambiguity");
                if !type_conflict {
                    let ty = p.lookup_in_scope(m, same, true).unwrap();
                    assert_eq!(p.def_path(ty), "rsim_test::a::A::Same", "{src}: type binding");
                }
            }
        }
        for variant in ["Same", "Same(u32)"] {
            let src = format!("mod a {{ pub enum A {{ {variant} }} }} mod b {{ pub const Same: u32 = 1; }} use a::A::*; use b::*;");
            let (mut p, m, diags) = replayed(&src, 2021);
            p.crates[p.mods[m as usize].krate as usize].validate = true;
            assert!(diags.is_empty() && p.errors.is_empty(), "{src}: {diags:?}, {:?}", p.errors);
            assert!(p.name_ambiguity(m, p.syms.get("Same").unwrap(), false, false).is_some(), "{src}: missing value ambiguity");
        }

        // The checked crate's replay gets both bindings from its unchecked dependency's glob table.
        let dep = format!("{a} mod b {{ pub const Same: u32 = 1; }} pub use a::A::*; pub use b::*;");
        let (mut p, m, diags) = replayed_with_dep("use dep::*;", 2021, Some(&dep));
        p.crates[p.mods[m as usize].krate as usize].validate = true;
        assert!(diags.is_empty() && p.errors.is_empty(), "dependency glob: {diags:?}, {:?}", p.errors);
        let same = p.syms.get("Same").unwrap();
        for (ns, path) in [(true, "dep::a::A::Same"), (false, "dep::b::Same")] {
            assert_eq!(p.def_path(p.lookup_in_scope(m, same, ns).unwrap()), path);
            assert!(p.name_ambiguity(m, same, ns, false).is_none(), "{path}: ambiguous dependency glob");
        }
        let empty = p.syms.get("Empty").unwrap();
        assert!(p.lookup_in_scope(m, empty, false).is_none(), "empty braced variant has a value binding");
        assert_eq!(p.def_path(p.lookup_in_scope(m, empty, true).unwrap()), "dep::a::A::Empty");
    }

    #[test]
    fn a_self_import_of_a_module_whose_name_is_also_a_re_exported_fn_is_determined() {
        // `use dep::render::{self, Timing}` where `dep` re-exports a fn `render` at its root
        let d = replay("mod dep { pub mod render { pub struct Timing; pub fn render() {} } pub use self::render::render; }\nuse dep::render::{self, Timing};\nfn main() { let _ = Timing; render::render(); }\n", 2021);
        assert!(!has(&d, "cannot determine", 2), "{d:?}");
        let d = replay("mod dep { pub mod render { pub struct Timing; } pub fn render() {} }\nuse dep::{render::{self, Timing}};\nuse dep::render::{self as r2};\nfn main() { let _ = Timing; }\n", 2021);
        assert!(d.iter().all(|(m, _)| !m.contains("cannot determine")), "{d:?}");
    }

    #[test]
    fn a_glob_shadowed_by_a_pending_import_cannot_be_determined() {
        // rustc tests/ui/imports/shadow-glob-module-resolution-1.rs
        let (p, _, d) = replayed("mod a { pub mod b { pub mod c {} } }\nuse a::*;\nuse b::c;\nuse c as b;\nfn main() {}\n", 2015);
        assert!(has(&d, "cannot determine resolution for the import", 3), "{d:?}");
        assert!(has(&d, "unresolved import `b::c`", 3), "{d:?}");
        assert!(!d.iter().any(|(_, l)| *l == 4), "{d:?}");
        // the two single imports wait on each other: the resolver binds them by forcing one, so the
        // replay's undetermined import is one the resolver marked forced (an internal error otherwise)
        assert_eq!(p.imports.iter().filter(|i| i.bound & BOUND_SETTLED != 0).count(), 2);
        assert!(d.iter().all(|(m, _)| !m.contains("internal error")), "{d:?}");
    }

    #[test]
    fn a_name_a_single_import_may_still_define_waits_for_it() {
        // (source, the value bound at the root, the item rustc binds it to); every order of the
        // imports binds the same item, and none is forced
        let ab = "mod a { pub mod t { pub fn g() {} } }\nmod b { pub mod t { pub fn g() {} } }\n";
        let cases = [
            // a path through a name a glob gives and a single import shadows
            (format!("{ab}use a::*;\nuse t::g;\nuse b::t;\n"), "g", "b::t::g"),
            (format!("{ab}use a::*;\nuse b::t;\nuse t::g;\n"), "g", "b::t::g"),
            (format!("{ab}use t::g;\nuse a::*;\nuse b::t;\n"), "g", "b::t::g"),
            // the shadowing import in a module a glob reaches
            (format!("{ab}mod m {{ pub use crate::a::*; pub use crate::b::t; }}\nuse m::*;\nuse t::g;\n"), "g", "b::t::g"),
            (format!("{ab}mod m {{ pub use crate::b::t; pub use crate::a::*; }}\nuse t::g;\nuse m::*;\n"), "g", "b::t::g"),
            // the import being resolved does not wait on itself
            ("mod a { pub mod t { pub fn t() {} } }\nuse a::*;\nuse t::t;\n".to_string(), "t", "a::t::t"),
            // a renaming import binds its new name
            ("mod a { pub mod t { pub fn g() {} } }\nmod b { pub mod u { pub fn g() {} } }\nuse a::*;\nuse t::g;\nuse b::u as t;\n".to_string(), "g", "b::u::g"),
            // a single import of a value leaves the type namespace to the glob
            ("mod a { pub mod t { pub fn g() {} } }\nmod b { pub fn t() {} }\nuse a::*;\nuse t::g;\nuse b::t;\n".to_string(), "g", "a::t::g"),
            ("mod a { pub mod t { pub fn g() {} } }\nmod b { pub fn t() {} }\nuse a::*;\nuse b::t;\nuse t::g;\n".to_string(), "g", "a::t::g"),
            // `extern crate` binds a name like a single import
            ("mod a { pub mod t { pub fn g() {} } }\npub fn g() {}\nuse a::*;\nuse t::g as h;\nextern crate self as t;\n".to_string(), "h", "g"),
        ];
        for (src, name, want) in cases {
            let src = format!("{src}fn main() {{}}\n");
            let (p, root, d) = replayed(&src, 2018);
            let got = p.syms.get(name).and_then(|n| p.mods[root as usize].values.get(&n)).map(|&x| p.def_path(x));
            assert_eq!(got, Some(format!("rsim_test::{want}")), "{src}");
            assert!(d.is_empty(), "{src}: {d:?}");
            assert!(p.imports.iter().all(|i| i.bound & BOUND_SETTLED == 0), "{src}: a forced binding");
        }
        // two child modules import the same name from the root, which has it through a glob: neither
        // private import can define a name another module sees, so neither waits on the other
        let defs = "mod defs { pub struct Literal; }\n";
        let kids = ["mod values { use crate::Literal; pub fn v(_: Literal) {} }\n", "mod instance { use crate::Literal; pub fn i(_: Literal) {} }\n"];
        for src in [format!("{defs}{}{}pub use values::*;\npub use instance::*;\npub use defs::*;\nfn main() {{}}\n", kids[0], kids[1]),
                    format!("{}{}pub use defs::*;\npub use instance::*;\npub use values::*;\n{defs}fn main() {{}}\n", kids[1], kids[0])] {
            let (p, _, d) = replayed(&src, 2018);
            assert!(d.is_empty(), "{src}: {d:?}");
            assert!(p.imports.iter().all(|i| i.bound & BOUND_SETTLED == 0), "{src}: a forced binding");
            let lit = p.syms.get("Literal").unwrap();
            for m in ["values", "instance"] {
                let m = (0..p.mods.len()).find(|&x| p.def_path(p.mods[x].def) == format!("rsim_test::{m}")).unwrap();
                assert_eq!(p.mods[m].types.get(&lit).map(|&x| p.def_path(x)).as_deref(), Some("rsim_test::defs::Literal"), "{src}");
            }
        }
        // the other namespace of an import found in one: its lookup goes on through a private glob of the
        // module (back to the root) to an open import of the same name, which the importing module cannot
        // see that way
        let tex = "mod texture { use crate::*; pub enum ReadbackError { NotRendered } }\nmod hal { pub use crate::texture::ReadbackError; }\n";
        for roots in ["pub use hal::*;\npub use crate::texture::ReadbackError;\n", "pub use crate::texture::ReadbackError;\npub use hal::*;\n"] {
            let src = format!("{tex}{roots}fn main() {{}}\n");
            let (p, root, d) = replayed(&src, 2018);
            assert!(d.is_empty(), "{src}: {d:?}");
            assert!(p.imports.iter().all(|i| i.bound & BOUND_SETTLED == 0), "{src}: a forced binding");
            let e = p.syms.get("ReadbackError").unwrap();
            let hal = (0..p.mods.len()).find(|&x| p.def_path(p.mods[x].def) == "rsim_test::hal").unwrap();
            for m in [root as usize, hal] {
                assert_eq!(p.mods[m].types.get(&e).map(|&x| p.def_path(x)).as_deref(), Some("rsim_test::texture::ReadbackError"), "{src}");
            }
        }
    }

    #[test]
    fn a_single_import_waits_for_the_other_namespace_through_pending_globs() {
        let facade = "mod facade { pub fn entry() {} pub use crate::middle::*; }";
        let item = "use facade::entry;";
        for prefix in [format!("{facade}\n{item}"), format!("{item}\n{facade}")] {
            let src = format!("{prefix}\nmod middle {{ pub use crate::source::*; }}\nmod source {{ pub type entry = u32; }}\nfn main() {{}}");
            let (p, root, d) = replayed(&src, 2018);
            assert!(d.is_empty(), "{src}: {d:?}");
            let name = p.syms.get("entry").unwrap();
            let m = &p.mods[root as usize];
            assert_eq!(p.def_path(*m.types.get(&name).unwrap()), "rsim_test::source::entry");
            assert_eq!(p.def_path(*m.values.get(&name).unwrap()), "rsim_test::facade::entry");
            assert!(p.imports.iter().all(|i| i.bound & BOUND_SETTLED == 0));
        }
    }

    #[test]
    fn repeated_glob_search_keeps_late_bindings_and_enum_variants() {
        let src = "
            mod facade {
                pub use crate::middle::*;
                pub use crate::Kind::*;
                pub fn first() {}
                pub fn second() {}
                pub fn entry() {}
            }
            use facade::{first, second, entry, Variant};
            mod middle { pub use crate::source::entry; }
            mod source { pub type entry = u32; }
            pub enum Kind { Variant }
            fn main() {}
        ";
        let (p, root, d) = replayed(src, 2018);
        assert!(d.is_empty(), "{d:?}");
        let m = &p.mods[root as usize];
        let name = p.syms.get("entry").unwrap();
        assert_eq!(p.def_path(*m.types.get(&name).unwrap()), "rsim_test::source::entry");
        assert_eq!(p.def_path(*m.values.get(&name).unwrap()), "rsim_test::facade::entry");
        let variant = p.syms.get("Variant").unwrap();
        assert_eq!(m.types.get(&variant), m.values.get(&variant));
        assert!(m.values.contains_key(&variant));
        assert!(p.imports.iter().all(|i| i.bound & BOUND_SETTLED == 0));
    }

    #[test]
    fn a_glob_cycle_answers_alike_in_every_import_order() {
        // `hub` and `ring` glob each other; `late` waits for an import, `both` has a namespace on each side
        let parts = [
            "mod hub { pub use crate::ring::*; pub use crate::leaf::*; pub fn both() {} }",
            "mod ring { pub use crate::hub::*; pub use crate::alias::late; pub type both = u32; }",
            "mod alias { pub use crate::leaf::deep as late; }",
            "mod leaf { pub fn deep() {} pub struct Leaf; }",
            "mod a { use crate::hub::{late, both, Leaf, deep}; }",
            "mod b { use crate::ring::{late, both, Leaf, deep}; }",
        ];
        for turn in 0..parts.len() {
            let mut order = parts;
            order.rotate_left(turn);
            for src in [order.join("\n"), order.iter().rev().copied().collect::<Vec<_>>().join("\n")] {
                let (p, root, d) = replayed(&format!("{src}\nfn main() {{}}"), 2021);
                assert!(!d.iter().any(|(m, _)| !m.starts_with("lint ")), "{src}: {d:?}");
                for user in ["a", "b"] {
                    let user = p.mods[root as usize].types[&p.syms.get(user).unwrap()];
                    let m = &p.mods[p.def(user).sub as usize];
                    let path = |types: bool, name: &str| p.def_path(*(if types { &m.types } else { &m.values }).get(&p.syms.get(name).unwrap()).unwrap());
                    assert_eq!(path(false, "late"), "rsim_test::leaf::deep");
                    assert_eq!(path(false, "deep"), "rsim_test::leaf::deep");
                    assert_eq!(path(true, "Leaf"), "rsim_test::leaf::Leaf");
                    assert_eq!(path(true, "both"), "rsim_test::ring::both");
                    assert_eq!(path(false, "both"), "rsim_test::hub::both");
                }
                assert!(p.imports.iter().all(|i| i.done && i.bound & BOUND_SETTLED == 0), "{src}");
            }
        }
    }

    #[test]
    fn a_visibility_a_pending_import_may_narrow_is_not_final() {
        // `probe` looks `f` up while `use outer;` is open and `pub(in outer)` reads crate-wide;
        // once it names `outer`, the globs of `hub` give `alt::f`, directly and through `far`
        let src = concat!(
            "mod hub { pub use outer::m::*; pub use alt::*; }\nmod far { pub use hub::*; }\n",
            "mod probe { use hub::f as _; use far::f as _; }\n",
            "mod outer { pub mod m { use outer; pub(in outer) fn f() {} } }\nmod alt { pub fn f() {} }\n",
            "mod a { use hub::f; }\nmod b { use far::f; }\nfn main() {}\n");
        let (p, root, _) = replayed(src, 2015);
        let f = p.syms.get("f").unwrap();
        for user in ["a", "b"] {
            let user = p.mods[root as usize].types[&p.syms.get(user).unwrap()];
            assert_eq!(p.def_path(p.mods[p.def(user).sub as usize].values[&f]), "rsim_test::alt::f");
        }
    }

    #[test]
    fn modules_that_only_re_export_one_glob_share_its_name_table() {
        let src = concat!("mod leaf { pub fn f() {} }\nmod w0 { pub use crate::leaf::*; }\nmod w1 { pub use crate::leaf::*; }\n",
            "mod w2 { pub use crate::w1::*; }\nmod own { pub use crate::w2::*; pub fn g() {} }\n",
            "mod x { pub use crate::y::*; }\nmod y { pub use crate::x::*; }\nfn main() {}\n");
        let (p, root, _) = replayed(src, 2021);
        let sub = |n: &str| p.def(p.mods[root as usize].types[&p.syms.get(n).unwrap()]).sub;
        let (f, g) = (p.syms.get("f").unwrap(), p.syms.get("g").unwrap());
        let mut t = RunTables::default();
        for (m, tables) in [("w0", 1), ("w2", 1), ("w1", 1), ("own", 2), ("x", 3), ("y", 3)] {
            let m = sub(m);
            assert!(t.glob_names.contains_key(&m) || t.index_settled(&p, m));
            assert_eq!(t.name_tables.len(), tables);
        }
        for m in ["w0", "w1", "w2"] {
            assert!(matches!(t.glob_name(sub(m), f, false), Some(GlobName::Final)));
            assert!(matches!(t.glob_name(sub(m), g, false), Some(GlobName::Absent)));
        }
        assert!(matches!(t.glob_name(sub("own"), g, false), Some(GlobName::Final)));
        assert!(matches!(t.glob_name(sub("y"), f, false), Some(GlobName::Absent)));
    }

    #[test]
    fn macro_import_names_follow_aliases_without_binding_the_source() {
        let (p, _, _) = replayed("use self::first as second; use self::stringify as first; fn main() {}", 2018);
        let bound = p.macro_import_binds();
        assert!(bound.contains(&p.syms.get("first").unwrap()));
        assert!(bound.contains(&p.syms.get("second").unwrap()));
        assert!(!bound.contains(&p.syms.get("stringify").unwrap()));
    }

    #[test]
    fn a_macro_name_a_single_import_may_still_define_waits_for_it() {
        // the macro scopes (macros.rs CrateScope) resolve like the items: every order of the imports
        // expands the macro of `b`
        let ab = "mod a { macro_rules! ma { () => { pub fn from_a() {} } } pub(crate) use ma as m; }\nmod b { macro_rules! mb { () => { pub fn from_b() {} } } pub(crate) use mb as m; }\n";
        let abt = "mod a { pub mod t { macro_rules! mc { () => { pub fn from_a() {} } } pub(crate) use mc; } }\nmod b { pub mod t { macro_rules! mc { () => { pub fn from_b() {} } } pub(crate) use mc; } }\n";
        let cases = [
            // a macro name a glob gives and a single import shadows
            (ab, "use a::*;\nuse self::m as n;\nuse b::m;\nn!();\n"),
            (ab, "use a::*;\nuse b::m;\nuse self::m as n;\nn!();\n"),
            (ab, "use self::m as n;\nuse a::*;\nuse b::m;\nn!();\n"),
            (ab, "use a::*;\nuse b::m;\nm!();\n"),
            (ab, "use b::m;\nuse a::*;\nm!();\n"),
            // a path to a macro through a module name a glob gives and a single import shadows
            (abt, "use a::*;\nuse t::mc as n;\nuse b::t;\nn!();\n"),
            (abt, "use a::*;\nuse b::t;\nuse t::mc as n;\nn!();\n"),
        ];
        for (items, uses) in cases {
            let src = format!("{items}{uses}fn main() {{}}\n");
            let (p, root, d) = replayed(&src, 2018);
            let has = |n: &str| p.syms.get(n).is_some_and(|s| p.mods[root as usize].values.contains_key(&s));
            assert!(has("from_b") && !has("from_a"), "{src}: from_a {} from_b {}", has("from_a"), has("from_b"));
            assert!(d.is_empty() && p.errors.is_empty(), "{src}: {d:?} {:?}", p.errors);
        }
    }

    #[test]
    fn a_glob_trait_binding_is_shadowed_by_its_binding_name_only() {
        // a module whose glob brings traits and which has items named like them: an `as _` import
        // (no name) and `use T as Ext` (shadowed by an `Ext`, not by a `T`) keep their traits'
        // methods in scope; a binding of the trait's own name is shadowed
        let src = concat!(
            "mod traits { pub trait Stream { fn timeout(&self) {} } pub trait Renamed { fn renamed(&self) {} } pub trait Named { fn named(&self) {} } }\n",
            "mod prelude { pub use crate::traits::Stream as _; pub use crate::traits::Renamed as Ext; pub use crate::traits::Named; }\n",
            "mod imp { use crate::prelude::*; pub struct Stream; pub struct Renamed; pub struct Named; }\n",
            "mod ext { use crate::prelude::*; pub struct Ext; }\nfn main() {}\n",
        );
        let (p, _, d) = replayed(src, 2018);
        assert!(d.is_empty(), "{d:?}");
        for (m, want) in [("imp", ["traits::Stream", "traits::Renamed"]), ("ext", ["traits::Stream", "traits::Named"])] {
            let m = (0..p.mods.len()).find(|&x| p.def_path(p.mods[x].def) == format!("rsim_test::{m}")).unwrap();
            let mut got: Vec<String> = p.traits_in_scope(m as u32).iter().map(|&t| p.def_path(t)).collect();
            got.sort();
            let mut want: Vec<String> = want.iter().map(|t| format!("rsim_test::{t}")).collect();
            want.sort();
            assert_eq!(got, want, "the traits in scope of {}", p.def_path(p.mods[m].def));
        }
    }

    #[test]
    fn two_globs_of_different_items_are_an_ambiguity_lint() {
        let d = replay("mod b { pub fn x() {} }\nmod c { pub fn x() {} }\nmod a { pub use super::b::*; pub use super::c::*; }\nmod user { use super::a::*; pub fn f() { x(); } }\nfn main() {}\n", 2018);
        // (the use site is judged by the checks that read `sim_ambiguity`; the replay itself has no complaint)
        assert!(d.is_empty(), "{d:?}");
    }

    #[test]
    fn a_glob_name_against_an_outer_scope_item_is_ambiguous() {
        // rustc: E0659 "a conflict between a name from a glob import and an outer scope"
        let d = replay("mod x { pub mod y {} }\nmod a { pub mod x { pub mod y {} } }\nfn main() {\n    use a::*;\n    use x::y;\n}\n", 2018);
        assert!(has(&d, "E0659: `x` is ambiguous", 5), "{d:?}");
    }

    #[test]
    fn plain_imports_report_nothing() {
        let d = replay("mod m { pub struct S; pub fn f() {} }\nuse m::{S, f};\nuse m::*;\nmod n { pub use crate::m::S as T; }\nfn main() { f(); }\n", 2018);
        assert!(d.is_empty(), "{d:?}");
    }

    #[test]
    fn an_import_cycle_through_single_imports_is_reported() {
        // rustc tests/ui/imports/cycle-import-in-std-1.rs with a module in place of `std`
        let d = replay("mod m { pub mod collections {} }\nfn main() {\n    use ops::{self as m};\n    use m::collections::{self as ops};\n}\n", 2018);
        assert!(has(&d, "unresolved import `ops`", 3), "{d:?}");
    }

    #[test]
    fn a_statement_macro_expanding_to_a_macro_call_has_no_trailing_semicolon_lint() {
        // rustc tests/ui/type-alias-enum-variants/enum-variant-generic-args-pass.rs: the `;` after the
        // outer call goes to the inner call's statement
        let src = "macro_rules! inner { ($e:expr) => ( assert!($e, \"x\"); ) }\nmacro_rules! outer { ($e:expr) => ( inner!($e) ) }\nfn main() { outer!(true); }\n";
        crate::macros::uses::record(true);
        let _ = crate::macros::uses::take_trailing_semis();
        replay(src, 2021);
        let t = crate::macros::uses::take_trailing_semis();
        crate::macros::uses::record(false);
        assert!(t.is_empty(), "{}", t.len());
    }

    #[test]
    fn a_block_ending_macro_call_is_expanded_once_while_recording_lint_uses() {
        // the trailing-semicolon probe parsed a block-ending call's expansion with macro expansion
        // on: a chain of statement macros nested through blocks (nom's alt_trait_inner!/succ!)
        // expanded 3^depth times under `makepad check` (9 calls here, 6561 expansions). A const
        // initializer so the body is parsed at load whatever the lazy-body mode.
        let mut src = String::from("macro_rules! step { (0) => { () };");
        for n in 1..=8 {
            src.push_str(&format!(" ({n}) => {{ {{ step!({}) }} }};", n - 1));
        }
        src.push_str(" }\nconst X: () = { step!(8) };\n");
        let sess = &std::sync::Arc::new(relax_session::Session::default());
        let path = std::env::temp_dir().join(format!("relax-rsim-expansions-{}.rs", std::process::id()));
        std::fs::write(&path, &src).unwrap();
        crate::macros::uses::record(true);
        let mut prog = Program::new(sess);
        let k = prog.load_crate("rsim_test", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), vec![]);
        crate::macros::uses::record(false);
        std::fs::remove_file(path).unwrap();
        let k = k.unwrap();
        let expansions: usize = prog.files.iter().zip(&prog.file_crate).filter(|(_, &c)| c == k).map(|(f, _)| f.exp_map.len()).sum();
        assert_eq!(expansions, 9, "expansions of a chain of 9 calls");
    }
}

/// What `macro_call_ambiguities` looks up in each file with calls, gathered in one pass over the
/// definitions, block modules and modules (in their order: the first of equally small spans wins,
/// as a search finds it).
struct CallScopes {
    /// by file: the innermost-first candidates of a call's scope, (lo, hi, module)
    blocks: crate::fxhash::HashMap<u32, Vec<(u32, u32, u32)>>,
    items: crate::fxhash::HashMap<u32, Vec<(u32, u32, u32)>>,
    /// the file's own module (no lexical parent)
    file_mod: crate::fxhash::HashMap<u32, u32>,
    /// the `macro_rules!` definitions by (file, name)
    rules: crate::fxhash::HashMap<(u32, Sym), Vec<DefId>>,
}

impl CallScopes {
    fn new(p: &Program, files: crate::fxhash::HashSet<u32>) -> Self {
        let mut blocks: crate::fxhash::HashMap<u32, Vec<(u32, u32, u32)>> = Default::default();
        for (&(f, b), &m) in p.block_mods.iter() {
            if !files.contains(&f) { continue; }
            let bl = p.files[f as usize].ast.block(BlockId(b));
            blocks.entry(f).or_default().push((bl.lo, bl.hi, m));
        }
        let mut items: crate::fxhash::HashMap<u32, Vec<(u32, u32, u32)>> = Default::default();
        let mut rules: crate::fxhash::HashMap<(u32, Sym), Vec<DefId>> = Default::default();
        for (i, d) in p.defs.iter().enumerate() {
            if !files.contains(&d.file) { continue; }
            if d.kind == DefKind::MacroRules { rules.entry((d.file, d.name)).or_default().push(DefId(i as u32)); }
            // (an inline `mod` item: the calls written in it resolve in that module)
            if d.item.0 != u32::MAX && !matches!(d.kind, DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy | DefKind::Prim(_) | DefKind::Field | DefKind::Variant | DefKind::MacroRules) {
                let it = p.files[d.file as usize].ast.item(d.item);
                items.entry(d.file).or_default().push((it.lo, it.hi, if d.kind == DefKind::Mod { d.sub } else { d.scope }));
            }
        }
        let mut file_mod: crate::fxhash::HashMap<u32, u32> = Default::default();
        for (i, md) in p.mods.iter().enumerate() {
            if !files.contains(&md.file) || md.lexical_parent.is_some() || p.def(md.def).kind != DefKind::Mod || p.def(md.def).sub as usize != i { continue; }
            file_mod.entry(md.file).or_insert(i as u32);
        }
        CallScopes { blocks, items, file_mod, rules }
    }

    /// The module whose scope a call at `pos` of `file` resolves in: the innermost body block that is a
    /// module, else the scope of the innermost item holding it.
    fn call_module(&self, p: &Program, file: u32, pos: u32) -> Option<u32> {
        p.files.get(file as usize)?;
        let inner = |v: Option<&Vec<(u32, u32, u32)>>| v.into_iter().flatten().filter(|(lo, hi, _)| *lo <= pos && pos < *hi).min_by_key(|(lo, hi, _)| hi - lo).map(|x| x.2);
        inner(self.blocks.get(&file)).or_else(|| inner(self.items.get(&file))).or_else(|| self.file_mod.get(&file).copied())
    }

    /// A `macro_rules! name` written before `pos` of `file` in the call's module or an enclosing one
    /// (rustc's MacroRules scopes, searched first: a result there is never ambiguous with a module's).
    fn textual_macro_at(&self, p: &Program, module: u32, file: u32, pos: u32, name: Sym) -> bool {
        let mut chain = Vec::new();
        let mut m = Some(module);
        while let Some(x) = m { chain.push(p.mods[x as usize].def); m = p.mods[x as usize].lexical_parent.or(p.mods[x as usize].parent_mod); }
        let Some(f) = p.files.get(file as usize) else { return false };
        self.rules.get(&(file, name)).into_iter().flatten().any(|&d| { let d = p.def(d); chain.contains(&d.parent) && f.ast.item(d.item).lo < pos })
    }
}
