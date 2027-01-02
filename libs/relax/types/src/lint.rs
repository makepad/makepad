//! Lint levels and the lint sink of `makepad check` (rustc_lint levels.rs, rustc_lint_defs).
//!
//! A lint's level at a definition is decided by the `allow` / `warn` / `deny` / `forbid` /
//! `expect` attributes on the definition and its enclosing items, modules and crate root (the
//! innermost attribute naming the lint or one of its groups wins; a `forbid` cannot be lowered
//! further in); `warnings` then re-levels whatever is still at Warn. A lint at Deny or Forbid is
//! an error of the check, at Warn a printed warning, at Allow nothing.
//!
//! Lints are only collected while the check enables the sink (`enable`): a run reports none.

use crate::ast::Attr;
use crate::program::{DefId, DefKind, Program, NO_DEF};
use relax_session::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level { Allow, Warn, Deny, Forbid }

pub struct Lint {
    pub name: &'static str,
    pub default: Level,
    /// the default level in edition 2024 code (rustc `@edition Edition2024 => level`)
    pub default_2024: Level,
    /// the lint groups it belongs to (besides `warnings`)
    pub groups: &'static [&'static str],
}

const fn level_of(k: crate::lint_table::LevelK) -> Level {
    match k {
        crate::lint_table::LevelK::Allow => Level::Allow,
        crate::lint_table::LevelK::Warn => Level::Warn,
        crate::lint_table::LevelK::Deny => Level::Deny,
        crate::lint_table::LevelK::Forbid => Level::Forbid,
    }
}

const fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() { return false; }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] { return false; }
        i += 1;
    }
    true
}

/// The lint `name` of the generated rustc table (lint_table.rs): its default level, its level
/// from edition 2024 on and its groups are rustc's. A name the table lacks does not compile.
pub const fn lint(name: &'static str) -> Lint {
    let mut i = 0;
    while i < crate::lint_table::LINTS.len() {
        let l = &crate::lint_table::LINTS[i];
        if same(l.0, name) {
            let default = level_of(l.1);
            let default_2024 = match l.2 {
                Some((ed, k)) if ed <= 2024 => level_of(k),
                _ => default,
            };
            return Lint { name, default, default_2024, groups: l.3 };
        }
        i += 1;
    }
    panic!("lint missing from lint_table.rs")
}

pub const UNUSED_MUT: Lint = lint("unused_mut");
/// Warn when a callable must outlive a lifetime that its signature's free lifetimes may not outlive.
pub const CALLABLE_OUTLIVES: Lint = Lint { name: "relax_callable_outlives", default: Level::Warn, default_2024: Level::Warn, groups: &[] };
pub const OVERFLOWING_LITERALS: Lint = lint("overflowing_literals");
pub const UNUSED_UNSAFE: Lint = lint("unused_unsafe");
pub const UNSAFE_OP_IN_UNSAFE_FN: Lint = lint("unsafe_op_in_unsafe_fn");
pub const STATIC_MUT_REFS: Lint = lint("static_mut_refs");
pub const UNREACHABLE_PATTERNS: Lint = lint("unreachable_patterns");
pub const COHERENCE_LEAK_CHECK: Lint = lint("coherence_leak_check");
pub const TYVAR_BEHIND_RAW_POINTER: Lint = lint("tyvar_behind_raw_pointer");
pub const AMBIGUOUS_ASSOCIATED_ITEMS: Lint = lint("ambiguous_associated_items");
pub const LATE_BOUND_LIFETIME_ARGUMENTS: Lint = lint("late_bound_lifetime_arguments");
pub const OVERLAPPING_RANGE_ENDPOINTS: Lint = lint("overlapping_range_endpoints");
pub const NON_CONTIGUOUS_RANGE_ENDPOINTS: Lint = lint("non_contiguous_range_endpoints");
pub const IRREFUTABLE_LET_PATTERNS: Lint = lint("irrefutable_let_patterns");
pub const BINDINGS_WITH_VARIANT_NAME: Lint = lint("bindings_with_variant_name");
pub const LONG_RUNNING_CONST_EVAL: Lint = lint("long_running_const_eval");
pub const ELIDED_LIFETIMES_IN_ASSOCIATED_CONSTANT: Lint = lint("elided_lifetimes_in_associated_constant");
pub const UNSAFE_CODE: Lint = lint("unsafe_code");
pub const MISSING_UNSAFE_ON_EXTERN: Lint = lint("missing_unsafe_on_extern");
pub const DEPRECATED_SAFE_2024: Lint = lint("deprecated_safe_2024");
pub const UNSAFE_ATTR_OUTSIDE_UNSAFE: Lint = lint("unsafe_attr_outside_unsafe");

const LEVEL_ATTRS: &[(&[u8], Level, bool)] = &[
    (b"allow", Level::Allow, false), (b"expect", Level::Allow, true), (b"warn", Level::Warn, false),
    (b"deny", Level::Deny, false), (b"forbid", Level::Forbid, false),
];

/// A lint level attribute: its level, whether it only expects, the names it lists with the
/// position of each, and its identity.
pub struct LevelAttr {
    pub level: Level,
    pub expect: bool,
    /// (name as written, position); tool lints keep their `::` path
    pub names: Vec<(String, u32)>,
    pub key: (u32, u32),
    pub reason: bool,
}

/// Identifies one name of one level attribute: (file, attribute token, name index).
pub type AttrKey = (u32, u32, u32);

pub fn parse_level_attr(prog: &Program, file: u32, a: &Attr) -> Option<LevelAttr> {
    let p = prog.src(file);
    let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
    if hi <= lo + 2 { return None; }
    let head = crate::cfg::tok_str(p, lo);
    let (level, expect) = LEVEL_ATTRS.iter().find(|(n, _, _)| *n == head).map(|x| (x.1, x.2))?;
    if crate::cfg::tok_str(p, lo + 1) != b"(" { return None; }
    let mut names: Vec<(String, u32)> = Vec::new();
    let mut cur = String::new();
    let mut start = 0u32;
    let mut reason = false;
    let mut i = lo + 2;
    let mut skip_value = false;
    let mut depth = 0u32;
    while i < hi {
        let t = crate::cfg::tok_str(p, i);
        match t {
            b"(" | b"[" | b"{" => { depth += 1; cur.clear(); skip_value = true; }
            b")" | b"]" | b"}" if depth > 0 => depth -= 1,
            b"," if depth > 0 => {}
            b")" | b"," => {
                if !cur.is_empty() && !skip_value { names.push((std::mem::take(&mut cur), start)); }
                cur.clear();
                skip_value = false;
                if t == b")" { break; }
            }
            b"=" => {
                // `reason = "..."`
                if cur == "reason" { reason = true; }
                cur.clear();
                skip_value = true;
            }
            b"::" => cur.push_str("::"),
            _ => {
                if cur.is_empty() { start = p.tok(i).lo; }
                // a literal is no lint name (E0452, reported by lint_levels)
                if cur.is_empty() && !t.first().is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') { skip_value = true; }
                if !skip_value { cur.push_str(&String::from_utf8_lossy(t)); }
            }
        }
        i += 1;
    }
    Some(LevelAttr { level, expect, names, key: (file, a.toks.lo), reason })
}

/// The groups a lint belongs to: the table's (rustc) and the ones its definition names.
fn groups_of(lint: &Lint) -> impl Iterator<Item = &'static str> {
    let table = crate::lint_table::LINTS.iter().find(|l| l.0 == lint.name).map(|l| l.3).unwrap_or(&[]);
    table.iter().copied().chain(lint.groups.iter().copied())
}

/// The name a lint is known by now (`bare_trait_object` was renamed `bare_trait_objects`).
pub fn current_name(n: &str) -> &str {
    if n == "bad_style" { return "nonstandard_style"; }
    crate::lint_table::RENAMED.iter().find(|(old, _)| *old == n).map_or(n, |(_, new)| new)
}

/// The attribute lists that apply at `def`, innermost first: the definition's own, then each
/// enclosing item's, module's (its `mod` item and its file's inner attributes) and the crate
/// root's inner attributes.
fn scopes(prog: &Program, def: DefId) -> Vec<(u32, Vec<Attr>)> {
    let mut out = Vec::new();
    let mut d = def;
    let mut guard = 0;
    while d != NO_DEF && guard < 256 {
        guard += 1;
        let dd = prog.def(d);
        let ast = &prog.files[dd.file as usize].ast;
        if dd.kind == DefKind::Mod {
            let m = &prog.mods[dd.sub as usize];
            let block = prog.block_owner.get(&dd.sub).is_some();
            if !block && dd.parent != NO_DEF {
                out.push((dd.file, ast.list(ast.item(dd.item).attrs).to_vec()));
            }
            // the module's own file (out-of-line module, crate root): its inner attributes
            if !block && (dd.parent == NO_DEF || m.file != dd.file) {
                let f = &prog.files[m.file as usize].ast;
                out.push((m.file, f.root_attrs.iter().copied().collect()));
            }
        } else if !matches!(dd.kind, DefKind::AnonConst | DefKind::Closure | DefKind::OpaqueTy | DefKind::Prim(_)) {
            out.push((dd.file, ast.list(ast.item(dd.item).attrs).to_vec()));
            // an item declared in a body: the attributes of the statements around it
            if dd.parent != NO_DEF {
                let mut owner = dd.parent;
                if prog.def(owner).kind == DefKind::Mod {
                    owner = prog.block_owner.get(&prog.def(owner).sub).copied().unwrap_or(NO_DEF);
                }
                while owner != NO_DEF && matches!(prog.def(owner).kind, DefKind::Closure | DefKind::AnonConst) { owner = prog.def(owner).parent; }
                if owner != NO_DEF && matches!(prog.def(owner).kind, DefKind::Fn | DefKind::AssocFn | DefKind::Const | DefKind::Static | DefKind::AssocConst) {
                    let a = stmt_attrs_around(prog, owner, dd.file, dd.item);
                    if !a.is_empty() { out.push((dd.file, a)); }
                }
            }
        }
        d = dd.parent;
    }
    out
}

/// The level of `lint` at `def`.
pub fn level(prog: &Program, def: DefId, lint: &Lint) -> Level {
    level_in(prog, def, &[], lint)
}

/// The level of `lint` at `def` under the attributes `inner` of a node inside it.
pub fn level_with(prog: &Program, def: DefId, inner: &[Attr], lint: &Lint) -> Level {
    level_in(prog, def, inner, lint)
}

/// The level of `lint` inside `def` under `inner`, the attributes of a node of its body (a
/// match arm) in the definition's file.
fn level_in(prog: &Program, def: DefId, inner: &[Attr], lint: &Lint) -> Level {
    resolve(prog, def, inner, lint, None).level
}

/// A lint's level at a node, and where it came from.
pub struct Resolved {
    pub level: Level,
    /// the `expect` attribute (name) that put the lint at this level
    pub expect: Option<AttrKey>,
    /// the level was set by `forbid` naming a group, or on the command line
    pub forbid_from_group: bool,
    /// the attribute name that last set the level, as written
    pub source: Option<String>,
}

/// rustc_lint levels.rs `LintLevelsBuilder`: the level of `lint` at `def` inside `inner`, every
/// attribute from the crate root inwards applied in order. `until` stops before that attribute
/// (the state an attribute sees).
pub fn resolve(prog: &Program, def: DefId, inner: &[Attr], lint: &Lint, until: Option<(u32, u32)>) -> Resolved {
    resolve_in(prog, def, def_file(prog, def), inner, lint, until)
}

fn def_file(prog: &Program, def: DefId) -> u32 { if def == NO_DEF { 0 } else { prog.def(def).file } }

/// `resolve` with the file the `inner` attributes are written in (a module's own `use` items
/// are in the module's file, not the file that declares the module).
pub fn resolve_in(prog: &Program, def: DefId, inner_file: u32, inner: &[Attr], lint: &Lint, until: Option<(u32, u32)>) -> Resolved {
    let mut scopes = scopes(prog, def);
    if !inner.is_empty() && def != NO_DEF {
        scopes.insert(0, (inner_file, inner.to_vec()));
    }
    let edition = prog.files[prog.def(def).file as usize].edition;
    let mut spec = Resolved { level: if edition >= 2024 { lint.default_2024 } else { lint.default }, expect: None, forbid_from_group: false, source: None };
    let mut warnings: Option<Level> = None;
    let mut forbid_warnings = false;
    let in_groups: Vec<&str> = groups_of(lint).collect();
    let matches = |n: &str| n == lint.name || in_groups.contains(&n);
    // rustc `insert_spec`
    let insert = |spec: &mut Resolved, level: Level, expect: Option<AttrKey>, is_group: bool, name: &str| {
        // a deny inside a forbid is ignored; any other lowering of a forbid is an error that
        // leaves it (or a future-compatibility warning for a forbidden group, which applies)
        if level == Level::Deny && spec.level == Level::Forbid { return; }
        // the lint cannot be expected: it would silence itself
        if expect.is_some() && lint.name == "unfulfilled_lint_expectations" { return; }
        if level != Level::Forbid && spec.level == Level::Forbid && !spec.forbid_from_group { return; }
        spec.level = level;
        spec.expect = expect;
        spec.forbid_from_group = level == Level::Forbid && is_group;
        spec.source = Some(name.to_string());
    };
    // the command line's levels (`-A unused`, `-D warnings`) come below every attribute
    for (l, n) in cmdline_levels() {
        let n = current_name(n);
        if matches(n) {
            insert(&mut spec, *l, None, n != lint.name, n);
        } else if n == "warnings" && !forbid_warnings {
            warnings = Some(*l);
            forbid_warnings = *l == Level::Forbid;
        }
    }
    'outer: for (file, attrs) in scopes.iter().rev() {
        for a in attrs {
            if until == Some((*file, a.toks.lo)) { break 'outer; }
            let Some(la) = parse_level_attr(prog, *file, a) else { continue };
            for (idx, (name, _)) in la.names.iter().enumerate() {
                let n = current_name(name);
                if matches(n) {
                    let key = if la.expect { Some((*file, a.toks.lo, idx as u32)) } else { None };
                    insert(&mut spec, la.level, key, n != lint.name, n);
                } else if n == "warnings" && !forbid_warnings {
                    warnings = Some(la.level);
                    forbid_warnings = la.level == Level::Forbid;
                }
            }
        }
    }
    // `-D warnings` / `forbid(warnings)` raise the lints that would only warn (but for the few
    // that opt out)
    if let (Level::Warn, Some(w)) = (spec.level, warnings) {
        if !matches!(lint.name, "forbidden_lint_groups" | "linker_messages") {
            spec.level = w;
            spec.forbid_from_group = w == Level::Forbid;
        }
    }
    // `--cap-lints`: no lint above it, whatever set it (rustc_middle lint.rs reveal_actual_level)
    if let Some(cap) = cmdline().cap {
        spec.level = spec.level.min(cap);
    }
    spec
}

static FULFILLED: Mutex<Vec<AttrKey>> = Mutex::new(Vec::new());

/// The expectations (`#[expect(..)]` names) a lint was reported under.
pub fn fulfilled_expectations() -> Vec<AttrKey> {
    std::mem::take(&mut *FULFILLED.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Restores a body's fulfilled expectations before the crate-wide expectation check.
pub(crate) fn merge_fulfilled(fulfilled: Vec<AttrKey>) {
    if !fulfilled.is_empty() { FULFILLED.lock().unwrap_or_else(|e| e.into_inner()).extend(fulfilled); }
}

/// Whether the command line sets any lint level (RELAX_LINT_FLAGS).
pub fn cmdline_set() -> bool {
    !cmdline_levels().is_empty()
}

fn cmdline_levels() -> &'static [(Level, String)] {
    &cmdline().levels
}

/// The lint flags of the command line, from `RELAX_LINT_FLAGS`: rustc's `-A/-W/-D/-F`
/// flags in order (e.g. `-A unused -D warnings`; the UI test harness passes `-A unused`, as
/// rustc's compiletest does) and `--cap-lints <level>`.
struct CmdLine {
    levels: Vec<(Level, String)>,
    cap: Option<Level>,
}

fn cmdline() -> &'static CmdLine {
    static FLAGS: std::sync::OnceLock<CmdLine> = std::sync::OnceLock::new();
    FLAGS.get_or_init(|| parse_cmdline(&std::env::var("RELAX_LINT_FLAGS").unwrap_or_default()))
}

fn parse_cmdline(v: &str) -> CmdLine {
    let word = |w: &str| match w { "allow" => Some(Level::Allow), "warn" => Some(Level::Warn), "deny" => Some(Level::Deny), "forbid" => Some(Level::Forbid), _ => None };
    let mut levels = Vec::new();
    let mut cap = None;
    let mut it = v.split_whitespace();
    while let Some(w) = it.next() {
        if w == "--cap-lints" {
            cap = it.next().and_then(word).or(cap);
            continue;
        }
        if let Some(l) = w.strip_prefix("--cap-lints=") {
            cap = word(l).or(cap);
            continue;
        }
        let (level, rest) = match w {
            "-A" | "--allow" => (Level::Allow, None),
            "-W" | "--warn" => (Level::Warn, None),
            "-D" | "--deny" => (Level::Deny, None),
            "-F" | "--forbid" => (Level::Forbid, None),
            _ if w.starts_with("-A") => (Level::Allow, Some(&w[2..])),
            _ if w.starts_with("-W") => (Level::Warn, Some(&w[2..])),
            _ if w.starts_with("-D") => (Level::Deny, Some(&w[2..])),
            _ if w.starts_with("-F") => (Level::Forbid, Some(&w[2..])),
            _ => continue,
        };
        if let Some(name) = rest.map(str::to_string).or_else(|| it.next().map(str::to_string)) {
            levels.push((level, name));
        }
    }
    CmdLine { levels, cap }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
pub fn reset_sink() {
    SINK.lock().unwrap_or_else(|e| e.into_inner()).clear();
    FULFILLED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    REPORT_SEQ.store(0, Ordering::Relaxed);
}

static SINK: Mutex<Vec<Reported>> = Mutex::new(Vec::new());
static REPORT_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// One report of the check: its level, the lint (`""`: a hard error of the check, no lint), the
/// definition whose scope it was reported in (its place in rustc's order: the body owner of a
/// body's lint, the module of an item's), when it was reported (`seq`: in report order on each
/// thread -- a body's lints are reported by one), its line and where the line points (file,
/// position: a stored body verdict keeps it relative to its owner, body_facts.rs StoredReport).
#[derive(Clone)]
pub struct Reported {
    pub level: Level,
    pub lint: &'static str,
    pub def: DefId,
    pub seq: u32,
    pub line: String,
    pub at: (u32, u32),
}

/// The next report's sequence number: a replayed body's reports take theirs in their stored order.
pub(crate) fn next_seq() -> u32 {
    REPORT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The text a report's line holds after its place (`path:line:col: `), the place as `file` and
/// `pos` give it now; None: the line does not start there.
pub(crate) fn line_tail<'a>(prog: &Program, line: &'a str, file: u32, pos: u32) -> Option<&'a str> {
    let path = prog.file_paths.get(file as usize)?;
    let (l, c) = prog.files.get(file as usize)?.error_line_col(pos);
    let rest = line.strip_prefix(path.as_str())?.strip_prefix(':')?;
    let rest = rest.strip_prefix(l.to_string().as_str())?.strip_prefix(':')?;
    rest.strip_prefix(c.to_string().as_str())?.strip_prefix(": ")
}

/// A report's line at `pos` of `file` with the text `tail` after its place.
pub(crate) fn line_at(prog: &Program, file: u32, pos: u32, tail: &str) -> String {
    let (l, c) = prog.files[file as usize].error_line_col(pos);
    format!("{}:{}:{}: {}", prog.file_paths[file as usize], l, c, tail)
}

/// A report kept with its place relative to its definition's item (a resident check's kept item
/// lints, check.rs): an edit elsewhere in the file moves it with the item (`relocated`).
#[derive(Clone)]
pub struct Placed {
    r: Reported,
    rel: u32,
    tail: String,
}

/// The item a definition's report can be placed relative to: an item of the file's own text.
fn anchor(prog: &Program, d: crate::program::DefId) -> Option<(u32, u32)> {
    use crate::program::DefKind as K;
    if d == crate::program::NO_DEF { return None; }
    let def = prog.def(d);
    // (a crate root's module has no item of its own)
    if def.kind == K::Mod && def.parent == crate::program::NO_DEF { return None; }
    if !matches!(def.kind, K::Fn | K::AssocFn | K::Struct | K::Union | K::Enum | K::Const | K::Static | K::Trait | K::Impl
        | K::TypeAlias | K::AssocConst | K::AssocTy | K::ForeignFn | K::ForeignStatic | K::ForeignTy | K::Mod) { return None; }
    let pf = &prog.files[def.file as usize];
    let lo = pf.ast.item(def.item).lo;
    (lo < pf.src_len).then_some((def.file, lo))
}

/// The file and item range of definition `d`'s item, when it has one in its file's own text
/// (`place` anchors reports there).
pub fn item_range(prog: &Program, d: crate::program::DefId) -> Option<(u32, u32, u32)> {
    let (file, lo) = anchor(prog, d)?;
    let def = prog.def(d);
    Some((file, lo, prog.files[file as usize].ast.item(def.item).hi))
}

/// `r` placed relative to its definition's item; None: it is not in that item's file text (in
/// another file, in code a macro wrote, outside the item's range: an outer attribute, whose
/// distance from the item text a comment between them can change unseen) or its line does not
/// start at its place.
pub fn place(prog: &Program, r: &Reported) -> Option<Placed> {
    let (file, lo, hi) = item_range(prog, r.def)?;
    let (f, pos) = r.at;
    if f != file || pos >= prog.files[file as usize].src_len || pos < lo || pos > hi { return None; }
    let tail = line_tail(prog, &r.line, file, pos)?.to_string();
    let pf = &prog.files[file as usize];
    let rel = crate::lexer::TokenOffsets::new(pf.bytes(lo, hi), pf.edition)?.encode(pos - lo)?;
    Some(Placed { r: r.clone(), rel, tail })
}

/// The report `p` where its definition's item is now; None: that is outside the file's text.
pub fn relocated(prog: &Program, p: &Placed) -> Option<Reported> {
    let (file, lo, hi) = item_range(prog, p.r.def)?;
    let pf = &prog.files[file as usize];
    let offset = crate::lexer::TokenOffsets::new(pf.bytes(lo, hi), pf.edition)?.decode(p.rel)?;
    let pos = lo.checked_add(offset).filter(|&x| x < pf.src_len)?;
    Some(Reported { line: line_at(prog, file, pos, &p.tail), at: (file, pos), ..p.r.clone() })
}

/// A lint's name as the lint table has it, for a stored report naming it; None: no such lint.
pub(crate) fn static_name(name: &str) -> Option<&'static str> {
    crate::lint_table::LINTS.iter().find(|l| l.0 == name).map(|l| l.0)
}

/// Whether file `f` is among `files` (None: every file): the passes a resident check runs on
/// the files a body edit changed only (check.rs) take such a filter.
pub fn in_files(files: Option<&std::collections::HashSet<u32>>, f: u32) -> bool { files.is_none_or(|s| s.contains(&f)) }

/// `makepad check` collects lints (nothing else does).
pub fn enable() { ENABLED.store(true, Ordering::Relaxed); }
pub fn enabled() -> bool { ENABLED.load(Ordering::Relaxed) && !SUPPRESSED.with(|s| s.get()) }
fn emitting() -> bool { enabled() && !crate::body_facts::discarding() }

thread_local! {
    static SUPPRESSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// while `capture` runs on this thread: its reports, kept out of the sink
    static CAPTURED: std::cell::RefCell<Option<Vec<Reported>>> = const { std::cell::RefCell::new(None) };
    /// while `capture_scoped` runs on this thread or on the one that handed it this task
    /// (`par_each`): where reports and met expectations go instead of the sinks
    static BUCKET: std::cell::RefCell<Option<std::sync::Arc<LintBucket>>> = const { std::cell::RefCell::new(None) };
}

/// What a `capture_scoped` pass reported and which expectations its reports met (each with
/// the file the report would have been in), from every thread it ran on.
#[derive(Default)]
pub struct LintBucket {
    pub reported: Mutex<Vec<Reported>>,
    pub fulfilled: Mutex<Vec<(AttrKey, u32)>>,
}

/// This thread's bucket made `b` until the guard drops (a pool task runs in its spawner's).
struct BucketGuard(Option<Option<std::sync::Arc<LintBucket>>>);
impl BucketGuard {
    fn enter(b: Option<std::sync::Arc<LintBucket>>) -> Self { BucketGuard(Some(BUCKET.with(|c| c.replace(b)))) }
}
impl Drop for BucketGuard {
    fn drop(&mut self) { if let Some(prev) = self.0.take() { BUCKET.with(|c| *c.borrow_mut() = prev); } }
}

fn current_bucket() -> Option<std::sync::Arc<LintBucket>> { BUCKET.with(|c| c.borrow().clone()) }

/// `f`, with what it reported and the expectations its reports met -- on this thread and on the
/// pool tasks `par_each` / `par_split` hand its work to -- kept out of the sinks: a resident
/// check keeps a file's item lints and replays them (`replay_reported_and_fulfilled`) while
/// the file is unchanged.
pub fn capture_scoped<R>(f: impl FnOnce() -> R) -> (R, Vec<Reported>, Vec<(AttrKey, u32)>) {
    let bucket = std::sync::Arc::new(LintBucket::default());
    let r = { let _g = BucketGuard::enter(Some(bucket.clone())); f() };
    let reported = std::mem::take(&mut *bucket.reported.lock().unwrap_or_else(|e| e.into_inner()));
    let fulfilled = std::mem::take(&mut *bucket.fulfilled.lock().unwrap_or_else(|e| e.into_inner()));
    (r, reported, fulfilled)
}

/// Reports and met expectations a `capture_scoped` pass kept, as the pass would have left them:
/// each report numbered after every report made so far, in its kept order.
pub fn replay_reported_and_fulfilled(reported: &[Reported], fulfilled: &[AttrKey]) {
    if !reported.is_empty() {
        let mut sink = SINK.lock().unwrap_or_else(|e| e.into_inner());
        for r in reported { let mut r = r.clone(); r.seq = next_seq(); sink.push(r); }
    }
    if !fulfilled.is_empty() { FULFILLED.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(fulfilled); }
}

/// A report to this thread's `capture`, its `capture_scoped` bucket, its body owner, or the
/// global sink, in that order.
fn sink(r: Reported) {
    let mut r = CAPTURED.with(|c| match c.borrow_mut().as_mut() {
        Some(v) => { v.push(r); None }
        None => Some(r),
    });
    if r.is_some() {
        if let Some(b) = current_bucket() { b.reported.lock().unwrap_or_else(|e| e.into_inner()).push(r.take().unwrap()); return; }
    }
    if r.is_some() && !crate::body_facts::record(|f| f.reported.push(r.take().unwrap())) { SINK.lock().unwrap_or_else(|e| e.into_inner()).push(r.unwrap()); }
}

/// Publishes a body's reports directly, preserving their sequence numbers and bypassing capture.
pub(crate) fn merge_reported(reported: Vec<Reported>) {
    if !reported.is_empty() { SINK.lock().unwrap_or_else(|e| e.into_inner()).extend(reported); }
}

/// `f`, and what it reported on this thread, kept out of the sink: a live save's lints of the
/// bodies it changed, while other threads' reports go on to it.
pub fn capture<R>(f: impl FnOnce() -> R) -> (R, Vec<Reported>) {
    struct Restore(Option<Option<Vec<Reported>>>);
    impl Drop for Restore {
        fn drop(&mut self) { if let Some(prev) = self.0.take() { CAPTURED.with(|c| *c.borrow_mut() = prev); } }
    }
    let mut restore = Restore(Some(CAPTURED.with(|c| c.replace(Some(Vec::new())))));
    let r = f();
    let prev = restore.0.take().unwrap_or_default();
    let got = CAPTURED.with(|c| c.replace(prev)).unwrap_or_default();
    (r, got)
}

/// Errors-only checks leave other threads' lint collection alone.
pub struct Suppress(bool);
impl Suppress {
    pub fn new() -> Self { Self(SUPPRESSED.with(|s| s.replace(true))) }
}
impl Drop for Suppress {
    fn drop(&mut self) { SUPPRESSED.with(|s| s.set(self.0)); }
}

/// Reports `lint` at `pos` of `file` in `def`'s scope: "path:line:col: error|warning: msg".
pub fn emit(prog: &Program, def: DefId, lint: &Lint, file: u32, pos: u32, msg: &str) {
    emit_in(prog, def, &[], lint, file, pos, msg)
}

/// A hard error of the check that is no lint (rustc's attribute parsing errors, `E0539` ..): no
/// level applies to it.
pub fn hard_error(prog: &Program, file: u32, pos: u32, msg: &str) {
    if !emitting() { return; }
    let (l, c) = prog.files[file as usize].error_line_col(pos);
    let line = format!("{}:{}:{}: error: {}", prog.file_paths[file as usize], l, c, msg);
    let _k = crate::zone_alloc::kept();
    let seq = REPORT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    sink(Reported { level: Level::Deny, lint: "", def: NO_DEF, seq, line, at: (file, pos) });
}

/// The level `emit_in` reports `lint` at, at `pos` of `file` in `def`'s scope: under the
/// attributes `inner`, or (none given) those around `pos`.
pub fn level_at(prog: &Program, def: DefId, inner: &[Attr], lint: &Lint, file: u32, pos: u32) -> Resolved {
    let around;
    let inner = if inner.is_empty() && def != NO_DEF {
        around = attrs_at(prog, def, file, pos, pos);
        &around[..]
    } else {
        inner
    };
    resolve_in(prog, def, file, inner, lint, None)
}

/// `emit` under the attributes `inner` of a node inside `def`'s body; none given: those around
/// `pos` in it (attrs_at).
pub fn emit_in(prog: &Program, def: DefId, inner: &[Attr], lint: &Lint, file: u32, pos: u32, msg: &str) {
    if !emitting() { return; }
    let spec = level_at(prog, def, inner, lint, file, pos);
    report(prog, def, lint, spec, file, pos, msg)
}

/// `emit` of a lint whose level is the one at `scope` (a definition, and a file and position in
/// it) while its line is at `pos` of `file`: a constant evaluation's lint (rustc const_eval
/// machine.rs: the level at the outermost frame's lint root, the span of what the evaluator is
/// interpreting, which can be in a function the constant calls).
pub fn emit_scoped(prog: &Program, scope: (DefId, u32, u32), lint: &Lint, file: u32, pos: u32, msg: &str) {
    if !emitting() { return; }
    let spec = level_at(prog, scope.0, &[], lint, scope.1, scope.2);
    report(prog, scope.0, lint, spec, file, pos, msg)
}

/// A warning no lint level reaches, at `pos` of `file` in `def`'s scope: rustc's const-eval
/// progress warning (const_eval machine.rs LongRunningWarn, shown even under `--cap-lints`),
/// ordered as `lint`'s reports are. The check prints identical lines once (rustc prints each).
pub fn progress_warning(prog: &Program, def: DefId, lint: &Lint, file: u32, pos: u32, msg: &str) {
    if !emitting() { return; }
    let (l, c) = prog.files[file as usize].error_line_col(pos);
    let line = format!("{}:{}:{}: warning: {}", prog.file_paths[file as usize], l, c, msg);
    let _k = crate::zone_alloc::kept();
    let seq = REPORT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    sink(Reported { level: Level::Warn, lint: lint.name, def, seq, line, at: (file, pos) });
}

/// `emit_in`'s report at the level `spec` resolved.
fn report(prog: &Program, def: DefId, lint: &Lint, spec: Resolved, file: u32, pos: u32, msg: &str) {
    let level = spec.level;
    if level == Level::Allow {
        if let Some(k) = spec.expect {
            if let Some(b) = current_bucket() { b.fulfilled.lock().unwrap_or_else(|e| e.into_inner()).push((k, file)); }
            else if !crate::body_facts::record(|f| f.fulfilled.push(k)) { FULFILLED.lock().unwrap_or_else(|e| e.into_inner()).push(k); }
        }
        return;
    }
    let (l, c) = prog.files[file as usize].error_line_col(pos);
    let kind = if level >= Level::Deny { "error" } else { "warning" };
    let line = format!("{}:{}:{}: {}: {} [{}]", prog.file_paths[file as usize], l, c, kind, msg, lint.name);
    let _k = crate::zone_alloc::kept();
    let seq = REPORT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    sink(Reported { level, lint: lint.name, def, seq, line, at: (file, pos) });
}

/// `f` on each of `items` on the pool's workers (RELAX_JOBS), the next free worker taking
/// the next item (the biggest first balance them), results in item order. A lint pass may run
/// its crates or items so: the sink takes reports from any thread, and the check's sort orders
/// them (check_order.rs), never the order they came in.
pub fn par_each<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    par_each_chunked(items, 1, f)
}

/// Keep nearby items on the same worker when they share queries. Leave
/// several claims per worker near the end to balance uneven work.
pub fn par_each_chunked<T: Sync, R: Send>(items: &[T], max_chunk: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let jobs = crate::preload::jobs().min(items.len());
    if jobs < 2 { return items.iter().map(&f).collect(); }
    let next = std::sync::atomic::AtomicUsize::new(0);
    // (a task reports where its spawner does: `capture_scoped`)
    let bucket = current_bucket();
    let parts: Vec<(usize, R)> = crate::pool::scope(|sc| {
        let hs: Vec<_> = (0..jobs).map(|_| sc.spawn(|| {
            let _g = BucketGuard::enter(bucket.clone());
            let mut out = Vec::new();
            loop {
                let count = if max_chunk <= 1 { 1 } else {
                    // This estimate only sizes the claim. The fetch_add assigns it.
                    let left = items.len().saturating_sub(next.load(Ordering::Relaxed));
                    if left == 0 { break; }
                    left.div_ceil(4 * jobs).min(max_chunk)
                };
                let start = next.fetch_add(count, Ordering::Relaxed);
                if start >= items.len() { break; }
                for (i, x) in items[start..].iter().take(count).enumerate() {
                    out.push((start + i, f(x)));
                }
            }
            out
        })).collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    in_index_order(items.len(), parts).collect()
}

/// A parallel map's `(index, result)` pairs in index order. Every index below `n` is there once
/// (a pool's workers claim each once), so each result goes to its slot: no sort.
pub fn in_index_order<R>(n: usize, parts: Vec<(usize, R)>) -> impl Iterator<Item = R> {
    debug_assert_eq!(parts.len(), n);
    let mut slots: Vec<Option<R>> = std::iter::repeat_with(|| None).take(n).collect();
    for (i, r) in parts { slots[i] = Some(r); }
    slots.into_iter().map(|r| r.expect("a parallel map left an index out"))
}

/// `f` over `items` into one list in item order, in `split` pool tasks' worth of slices
/// (`split` 1 or few items: on this thread).
pub(crate) fn par_split<T: Sync, R: Send>(items: &[T], split: usize, f: impl Fn(&T, &mut Vec<R>) + Sync) -> Vec<R> {
    let run = |slice: &[T]| { let mut out = Vec::new(); for x in slice { f(x, &mut out); } out };
    if split < 2 || items.len() < 2 * split { return run(items); }
    let slices: Vec<&[T]> = items.chunks(items.len().div_ceil(split * 4)).collect();
    par_each(&slices, |s| run(s)).into_iter().flatten().collect()
}

/// The lints reported since the last take: (errors, warnings).
pub fn take() -> (Vec<String>, Vec<String>) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    // (a diagnostic reported twice -- a body checked again by the second borrowck -- is one)
    let mut seen = std::collections::HashSet::new();
    for r in take_reported() {
        if !seen.insert(r.line.clone()) { continue; }
        if r.level >= Level::Deny { errors.push(r.line) } else { warnings.push(r.line) }
    }
    (errors, warnings)
}

/// How many expectations reports have met so far: with `reported_len`, whether a pass said
/// anything at all.
pub fn fulfilled_len() -> usize {
    FULFILLED.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// How many reports `take_reported` would return now: the reports a pass made are the ones
/// between its start's and its end's count (`makepad check`'s verdict reuse tags them).
pub fn reported_len() -> usize {
    SINK.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Everything reported since the last take, in report order (a report made twice is there twice).
pub fn take_reported() -> Vec<Reported> {
    std::mem::take(&mut *SINK.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Whether a hard error of the check (no lint) was reported since the last take.
pub fn has_hard_error() -> bool {
    SINK.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|r| r.lint.is_empty())
}

/// rustc's late lints: what its late lint pass and the checks after the required analyses
/// (misc_checking_3: dead code, private interfaces, lint expectations) report. A check whose
/// required analyses failed reports none of them (rustc_interface passes.rs analysis).
pub fn is_late(lint: &str) -> bool {
    crate::lint_table::LATE.binary_search(&lint).is_ok()
}

// ---------------------------------------------------------------- overflowing_literals

/// rustc_lint types/literal.rs: an integer literal whose value does not fit its type (a negated
/// signed literal may reach the type's minimum), a float literal that is infinite in its type.
pub fn check_literals(prog: &Program, tcx: &crate::tcx::Tcx, body: &crate::typeck::Body) {
    use crate::ast::{ExprKind, LitKind, UnOp};
    use crate::types::TyKind;
    if !enabled() { return; }
    let pf = &prog.files[body.file as usize];
    let ast = &pf.ast;
    let n = body.expr_ty.len();
    // (the negated literal -> where the negation starts: rustc reports a negated literal at the
    // negation, literal.rs lint_int_literal `negated_expr_span`)
    let mut negated = std::collections::HashMap::new();
    for i in 0..n {
        let e = body.expr_at(i);
        if !body.expr_typed.get(i) { continue; }
        if let ExprKind::Unary(UnOp::Neg, x) = ast.expr(e).kind() { negated.insert(x.0, ast.expr(e).lo); }
    }
    for i in 0..n {
        let e = body.expr_at(i);
        if !body.expr_typed.get(i) { continue; }
        let ex = ast.expr(e);
        let kind = match ex.kind() { ExprKind::Lit(k @ (LitKind::Int | LitKind::Float)) => k, _ => continue };
        let t = body.expr_ty[i];
        let text = std::str::from_utf8(pf.bytes(ex.lo, ast.expr_hi(e))).unwrap_or("");
        let neg_at = negated.get(&e.0).copied();
        let neg = neg_at.is_some();
        match (kind, tcx.tys.kind(t)) {
            (LitKind::Int, TyKind::Int(p)) => {
                let (bytes, signed) = tcx.tys.int_info(*p);
                let Some(v) = crate::const_fold::parse_int_lit(text) else { continue };
                let bits = bytes * 8;
                let (max, min_abs) = if signed { ((1u128 << (bits - 1)) - 1, 1u128 << (bits - 1)) } else { (if bits == 128 { u128::MAX } else { (1u128 << bits) - 1 }, 0) };
                let out = if neg && signed { v > min_abs } else { v > max };
                // a negated unsigned literal is E0600 (typeck), not this lint
                if out && !(neg && !signed) {
                    let ty = crate::typeck::ty_to_string(false, prog, tcx, t);
                    let lit = if neg { format!("-{}", text) } else { text.to_string() };
                    let range = if signed { format!("-{}..={}", min_abs, max) } else { format!("0..={}", max) };
                    emit_in(prog, body.def, &attrs_around_expr(prog, body.def, body.file, e), &OVERFLOWING_LITERALS, body.file, neg_at.unwrap_or(ex.lo),
                        &format!("literal out of range for `{}` -- the literal `{}` does not fit into the type `{}` whose range is `{}`", ty, lit, ty, range));
                }
            }
            (LitKind::Float, TyKind::Float(_)) => {
                let ty = crate::typeck::ty_to_string(false, prog, tcx, t);
                let digits: String = text.chars().filter(|c| *c != '_').collect();
                let digits = digits.trim_end_matches("f32").trim_end_matches("f64");
                let inf = match ty.as_str() {
                    "f32" => digits.parse::<f32>().is_ok_and(|v| v.is_infinite()),
                    "f64" => digits.parse::<f64>().is_ok_and(|v| v.is_infinite()),
                    _ => false,
                };
                if inf {
                    emit_in(prog, body.def, &attrs_around_expr(prog, body.def, body.file, e), &OVERFLOWING_LITERALS, body.file, ex.lo,
                        &format!("literal out of range for `{}` -- the literal `{}` does not fit into the type `{}` and will be converted to `{}::INFINITY`", ty, text, ty, ty));
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- shared helpers

/// Whether the code at `pos` is expanded from a macro of another crate, a built-in macro, a
/// derive or a proc macro (the tokens it made, not the input it passed on): rustc does not
/// report lints there (`Span::in_external_macro`).
pub fn external(prog: &Program, file: u32, pos: u32) -> bool {
    let pf = &prog.files[file as usize];
    matches!(pf.expansion_kind(pos), crate::parser::ExpnKind::ExternalRules | crate::parser::ExpnKind::Builtin) || pf.made_by_proc_macro(pos)
}

/// The attribute list's leading path (`allow`, `repr`, `doc`, `rustfmt::skip`) as bytes. An unsafe
/// attribute's path is inside its `unsafe(..)`: `no_mangle` of `#[unsafe(no_mangle)]` as of
/// `#[no_mangle]` (rustc_ast `AttrItem::unsafety` wraps the path, it is not one).
pub fn attr_path(prog: &Program, file: u32, a: &Attr) -> Vec<u8> {
    let p = prog.src(file);
    let (mut lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
    if hi > lo + 2 && crate::cfg::tok_str(p, lo) == b"unsafe" && crate::cfg::tok_str(p, lo + 1) == b"(" {
        lo += 2;
    }
    let mut name: Vec<u8> = Vec::new();
    let mut i = lo;
    // (`)` closes `unsafe(..)`: `#[unsafe(no_mangle)]`'s path ends there)
    while i < hi && !matches!(crate::cfg::tok_str(p, i), b"(" | b")" | b"=" | b"[" | b"{") {
        name.extend_from_slice(crate::cfg::tok_str(p, i));
        i += 1;
    }
    name
}

/// An attribute's tokens joined by spaces (`crate_type = "lib"`).
pub fn attr_text(prog: &Program, file: u32, a: &Attr) -> String {
    let p = prog.src(file);
    (a.toks.lo as usize..a.toks.hi as usize).map(|i| String::from_utf8_lossy(crate::cfg::tok_str(p, i)).into_owned()).collect::<Vec<_>>().join(" ")
}

/// Whether one of `attrs` is the attribute `name` (a plain path).
pub fn has_attr(prog: &Program, file: u32, attrs: &[Attr], name: &str) -> bool {
    attrs.iter().any(|a| attr_path(prog, file, a) == name.as_bytes())
}

/// The words inside an attribute's parentheses (`repr(C, packed)`: `C`, `packed`), flat.
pub fn attr_args(prog: &Program, file: u32, a: &Attr) -> Vec<String> {
    let p = prog.src(file);
    let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
    let mut out = Vec::new();
    let mut i = lo;
    while i < hi && crate::cfg::tok_str(p, i) != b"(" { i += 1; }
    i += 1;
    while i < hi {
        let t = crate::cfg::tok_str(p, i);
        if !matches!(t, b"," | b")" | b"(") { out.push(String::from_utf8_lossy(t).into_owned()); }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------- lint definitions
// (rustc_lint_defs builtin.rs, rustc_lint: name, default level, groups; `warnings` applies to all)

pub const NON_CAMEL_CASE_TYPES: Lint = lint("non_camel_case_types");
pub const NON_SNAKE_CASE: Lint = lint("non_snake_case");
pub const NON_UPPER_CASE_GLOBALS: Lint = lint("non_upper_case_globals");
pub const UNREACHABLE_CODE: Lint = lint("unreachable_code");
pub const UNUSED_VARIABLES: Lint = lint("unused_variables");
pub const UNUSED_ASSIGNMENTS: Lint = lint("unused_assignments");

/// The attributes of the statements, arms and blocks around the item `item` declared in the body
/// of `owner` (outermost first), as rustc's lint level builder sees them.
fn stmt_attrs_around(prog: &Program, owner: DefId, file: u32, item: crate::ast::ItemId) -> Vec<Attr> {
    use crate::ast::*;
    use crate::ast_visit::{self, Visitor};
    struct Find<'a> { ast: &'a Ast, item: ItemId, stack: Vec<Attr>, found: Option<Vec<Attr>> }
    impl<'a> Visitor<'a> for Find<'a> {
        fn ast(&self) -> &'a Ast { self.ast }
        fn enter_attrs(&mut self, attrs: List<Attr>) { self.stack.extend_from_slice(self.ast.list(attrs)); }
        fn leave_attrs(&mut self, attrs: List<Attr>) {
            let n = self.ast.list(attrs).len();
            self.stack.truncate(self.stack.len() - n);
        }
        fn stmt(&mut self, s: &Stmt, _b: BlockId) {
            if self.found.is_some() { return; }
            if let Stmt::Item(i) = *s {
                if i == self.item { self.found = Some(self.stack.clone()); }
                return;
            }
            ast_visit::walk_stmt(self, s);
        }
    }
    let od = prog.def(owner);
    let ast = &prog.files[od.file as usize].ast;
    if od.file != file { return Vec::new(); }
    parse_owner(prog, od.file, od.item);
    let mut f = Find { ast, item, stack: Vec::new(), found: None };
    match ast.item(od.item).kind {
        ItemKind::Fn(..) => {
            if let Ok(Some(b)) = prog.fn_body(od.file, od.item) { f.block(b); }
        }
        ItemKind::Const(..) | ItemKind::Static(..) => {
            if let Ok(Some(e)) = prog.const_body(od.file, od.item) { f.expr(e); }
        }
        _ => {}
    }
    f.found.unwrap_or_default()
}

/// The attributes of the statements, arms and blocks around expression `target` in the body that
/// holds `def` (outermost first): rustc's lint level builder has a level per HIR node.
fn attrs_around_expr(prog: &Program, def: DefId, file: u32, target: crate::ast::ExprId) -> Vec<Attr> {
    use crate::ast::*;
    use crate::ast_visit::{self, Visitor};
    struct Find<'a> { ast: &'a Ast, target: ExprId, stack: Vec<Attr>, found: Option<Vec<Attr>> }
    impl<'a> Visitor<'a> for Find<'a> {
        fn ast(&self) -> &'a Ast { self.ast }
        fn enter_attrs(&mut self, attrs: List<Attr>) { self.stack.extend_from_slice(self.ast.list(attrs)); }
        fn leave_attrs(&mut self, attrs: List<Attr>) {
            let n = self.ast.list(attrs).len();
            self.stack.truncate(self.stack.len() - n);
        }
        fn expr(&mut self, e: ExprId) {
            if self.found.is_some() { return; }
            if e == self.target { self.found = Some(self.stack.clone()); return; }
            ast_visit::walk_expr(self, e);
        }
    }
    let mut owner = def;
    while owner != NO_DEF && matches!(prog.def(owner).kind, DefKind::Closure | DefKind::AnonConst) { owner = prog.def(owner).parent; }
    if owner == NO_DEF { return Vec::new(); }
    let od = prog.def(owner);
    if od.file != file || od.item.0 == u32::MAX { return Vec::new(); }
    parse_owner(prog, od.file, od.item);
    let ast = &prog.files[od.file as usize].ast;
    let mut f = Find { ast, target, stack: Vec::new(), found: None };
    match ast.item(od.item).kind {
        ItemKind::Fn(..) => {
            if let Ok(Some(b)) = prog.fn_body(od.file, od.item) { f.block(b); }
        }
        ItemKind::Const(..) | ItemKind::Static(..) => {
            if let Ok(Some(e)) = prog.const_body(od.file, od.item) { f.expr(e); }
        }
        _ => {}
    }
    f.found.unwrap_or_default()
}

/// The attributes of the statements, arms and blocks around the expression the macro call written at
/// `call` expanded to, in the body of `owner` (outermost first): rustc's lint level builder sees them
/// at the call's expansion.
pub fn attrs_at_call(prog: &Program, owner: DefId, file: u32, call: u32) -> Vec<Attr> {
    use crate::ast::*;
    use crate::ast_visit::{self, Visitor};
    struct Find<'a> { ast: &'a Ast, pf: &'a crate::parser::ParsedFile, call: u32, stack: Vec<Attr>, found: Option<Vec<Attr>> }
    impl<'a> Visitor<'a> for Find<'a> {
        fn ast(&self) -> &'a Ast { self.ast }
        fn enter_attrs(&mut self, attrs: List<Attr>) { self.stack.extend_from_slice(self.ast.list(attrs)); }
        fn leave_attrs(&mut self, attrs: List<Attr>) {
            let n = self.ast.list(attrs).len();
            self.stack.truncate(self.stack.len() - n);
        }
        fn expr(&mut self, e: ExprId) {
            if self.found.is_some() { return; }
            let lo = self.ast.expr(e).lo;
            if lo as usize >= self.pf.src_len as usize && self.pf.diagnostic_pos(lo) == self.call { self.found = Some(self.stack.clone()); return; }
            ast_visit::walk_expr(self, e);
        }
    }
    let od = prog.def(owner);
    if od.file != file || od.item.0 == u32::MAX || !has_body_item(od.kind) { return Vec::new(); }
    parse_owner(prog, od.file, od.item);
    let pf = &prog.files[od.file as usize];
    let ast = &pf.ast;
    let mut f = Find { ast, pf, call: pf.diagnostic_pos(call), stack: Vec::new(), found: None };
    match ast.item(od.item).kind {
        ItemKind::Fn(..) => {
            if let Ok(Some(b)) = prog.fn_body(od.file, od.item) { f.block(b); }
        }
        ItemKind::Const(..) | ItemKind::Static(..) => {
            if let Ok(Some(e)) = prog.const_body(od.file, od.item) { f.expr(e); }
        }
        _ => {}
    }
    f.found.unwrap_or_default()
}

/// Whether impl `d` is the output of `#[derive]` (`#[automatically_derived]`; Relax expands
/// derives as built-in macro output).
pub fn is_automatically_derived(prog: &Program, d: DefId) -> bool {
    let def = prog.def(d);
    if def.kind != DefKind::Impl { return false; }
    let ast = &prog.files[def.file as usize].ast;
    let item = ast.item(def.item);
    has_attr(prog, def.file, ast.list(item.attrs), "automatically_derived")
        || derived(prog, d)
}

/// Whether a definition of this kind is an item with parameters or a body whose nodes can sit
/// under attributes (fns, consts, statics). A module's def has none: a crate root's, or a module
/// whose def names no item of its own, carries a placeholder item id (no item of that file).
/// An owner can be an item inside a body the file's load skipped and nothing demanded yet (an
/// item in a fn body): the file's lazily parsed bodies are parsed first then, as a body reader
/// (Program::fn_body) parses them on its first need, so the attribute lookups can read the item.
pub(crate) fn parse_owner(prog: &Program, file: u32, item: crate::ast::ItemId) {
    if !prog.files[file as usize].ast.has_item(item) {
        prog.part_idents(file);
    }
}

fn has_body_item(kind: DefKind) -> bool {
    matches!(kind, DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn | DefKind::Const | DefKind::AssocConst | DefKind::Static | DefKind::ForeignStatic)
}

/// The attributes of the parameters, statements, arms, blocks and fields around the source span
/// `lo..hi` of the body that holds `def` (outermost first). rustc's lint level builder gives every
/// HIR node the levels of the attributes around it (`#[allow(unused_mut)] let mut x = ..`, an
/// attributed block statement, a match arm), and a lint reported at a node of a body is under
/// them. The node is a binding whose name lies in the span, else the innermost expression that
/// holds it; a span no node of the body holds has none (an item's own position).
pub fn attrs_at(prog: &Program, def: DefId, file: u32, lo: u32, hi: u32) -> Vec<Attr> {
    use crate::ast::*;
    use crate::ast_visit::{self, Visitor};
    struct Find<'a> { ast: &'a Ast, lo: u32, hi: u32, stack: Vec<Attr>, expr: Option<Vec<Attr>>, binding: Option<Vec<Attr>> }
    impl<'a> Visitor<'a> for Find<'a> {
        fn ast(&self) -> &'a Ast { self.ast }
        fn enter_attrs(&mut self, attrs: List<Attr>) { self.stack.extend_from_slice(self.ast.list(attrs)); }
        fn leave_attrs(&mut self, attrs: List<Attr>) { ast_visit::pop_attrs(&mut self.stack, self.ast, attrs); }
        fn expr(&mut self, e: ExprId) {
            if self.binding.is_some() { return; }
            let x = self.ast.expr(e);
            // (pre-order: a node inside one that holds the span comes later and is deeper)
            if x.lo <= self.lo && if self.hi > self.lo { self.hi <= self.ast.expr_hi(e) } else { self.lo < self.ast.expr_hi(e) } {
                self.expr = Some(self.stack.clone());
            }
            ast_visit::walk_expr(self, e);
        }
        fn pat(&mut self, p: PatId) {
            if self.binding.is_some() { return; }
            if let Pat::Ident { name, .. } = *self.ast.pat(p) {
                if name.lo >= self.lo && name.lo < self.hi.max(self.lo + 1) {
                    self.binding = Some(self.stack.clone());
                    return;
                }
            }
            ast_visit::walk_pat(self, p);
        }
    }
    let mut owner = def;
    while owner != NO_DEF && matches!(prog.def(owner).kind, DefKind::Closure | DefKind::AnonConst) { owner = prog.def(owner).parent; }
    if owner == NO_DEF { return Vec::new(); }
    let od = prog.def(owner);
    if od.file != file || od.item.0 == u32::MAX || !has_body_item(od.kind) { return Vec::new(); }
    parse_owner(prog, od.file, od.item);
    let pf = &prog.files[od.file as usize];
    let ast = &pf.ast;
    let item = ast.item(od.item);
    // (a span outside the item is none of its body's nodes; one in the text of a macro's
    // expansion is when the call is written in the item: the attributes the expansion puts
    // around the tokens passed in, `#[allow(unused_unsafe)] Box::new(move || $body)`, apply to
    // them, as rustc's levels follow the HIR parents)
    if !pf.expands_within(lo, item.lo, item.hi) { return Vec::new(); }
    let mut f = Find { ast, lo, hi, stack: Vec::new(), expr: None, binding: None };
    match item.kind {
        ItemKind::Fn(sig, _, _) => {
            for p in ast.list(ast.fn_sig(sig).params) {
                f.enter_attrs(p.attrs);
                f.pat(p.pat);
                f.leave_attrs(p.attrs);
            }
            if let Ok(Some(b)) = prog.fn_body(od.file, od.item) { f.block(b); }
        }
        ItemKind::Const(..) | ItemKind::Static(..) => {
            if let Ok(Some(e)) = prog.const_body(od.file, od.item) { f.expr(e); }
        }
        _ => {}
    }
    f.binding.or(f.expr).unwrap_or_default()
}

/// The innermost item of `file` whose source contains `pos` (the scope a lint reported from a
/// context without a definition belongs to); the crate root module when none does.
pub fn def_at(prog: &Program, file: u32, pos: u32) -> DefId {
    let ast = &prog.files[file as usize].ast;
    let mut best: Option<(u32, DefId)> = None;
    for i in 0..prog.defs.len() {
        let d = &prog.defs[i];
        if d.file != file || matches!(d.kind, DefKind::Mod | DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy | DefKind::Prim(_) | DefKind::Field | DefKind::Variant | DefKind::MacroRules) { continue; }
        let it = ast.item(d.item);
        if pos >= it.lo && pos < it.hi {
            let size = it.hi - it.lo;
            if best.map_or(true, |(s, _)| size < s) { best = Some((size, DefId(i as u32))); }
        }
    }
    match best {
        Some((_, d)) => d,
        None => {
            let c = prog.file_crate[file as usize];
            prog.mods[prog.crates[c as usize].root_mod as usize].def
        }
    }
}

pub const AMBIGUOUS_GLOB_IMPORTS: Lint = lint("ambiguous_glob_imports");

/// The message of a privacy / ambiguity finding as an error, or None when it is the lint
/// `ambiguous_glob_imports` (emitted here under the levels in force at `pos`).
pub fn privacy_diag(prog: &Program, file: u32, pos: u32, e: &crate::program::PrivacyError) -> Option<String> {
    if !e.lint { return Some(prog.privacy_message(e)); }
    if emitting() {
        let def = def_at(prog, file, pos);
        let n = prog.syms.str(e.name);
        emit(prog, def, &AMBIGUOUS_GLOB_IMPORTS, file, pos, &format!("`{n}` is ambiguous"));
    }
    None
}

pub const AMBIGUOUS_IMPORT_VISIBILITIES: Lint = lint("ambiguous_import_visibilities");

/// What rustc's import resolution reports beyond Relax's own import errors (the replay in
/// front's program/rsim.rs): errors, and the lints `ambiguous_glob_imports` /
/// `ambiguous_import_visibilities` under the levels in force at the import.
pub fn import_resolution_diags(prog: &mut Program, own: &[bool]) -> Vec<String> {
    use relax_front::program::SimKind;
    let mut errors = Vec::new();
    if prog.sim_diags.is_none() { prog.own_crates = own.to_vec(); prog.run_import_sim(own); }
    let diags = prog.sim_diags.take().unwrap_or_default();
    let prog: &Program = prog;
    for d in diags {
        match d.kind {
            SimKind::Error if d.msg.starts_with("E0") => errors.push(prog.record_error(d.file, d.pos, "resolve", d.msg)),
            SimKind::Error => errors.push(prog.record_uncoded_error(d.file, d.pos, "resolve", d.msg)),
            SimKind::Lint(name) => {
                if !enabled() { continue; }
                let def = def_at(prog, d.file, d.pos);
                let l = match name { "ambiguous_import_visibilities" => AMBIGUOUS_IMPORT_VISIBILITIES, _ => AMBIGUOUS_GLOB_IMPORTS };
                emit(prog, def, &l, d.file, d.pos, &d.msg);
            }
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_workers_visit_each_item_once_and_return_input_order() {
        let items: Vec<usize> = (0..4099).collect();
        let visited: Vec<_> = items.iter().map(|_| AtomicBool::new(false)).collect();
        let output = par_each_chunked(&items, 128, |&i| {
            assert!(!visited[i].swap(true, Ordering::Relaxed), "repeated item {i}");
            i
        });
        assert_eq!(output, items);
    }

    #[test]
    fn renamed_lints_resolve_to_their_new_name() {
        assert_eq!(current_name("bare_trait_object"), "bare_trait_objects");
        assert_eq!(current_name("bad_style"), "nonstandard_style");
        assert_eq!(current_name("dead_code"), "dead_code");
    }

    #[test]
    fn the_lint_table_knows_groups() {
        let l = crate::lint_table::LINTS.iter().find(|l| l.0 == "unused_imports").unwrap();
        assert!(l.3.contains(&"unused"));
        let f = crate::lint_table::LINTS.iter().find(|l| l.0 == "ambiguous_glob_imports").unwrap();
        assert!(f.3.contains(&"future_incompatible"));
        assert!(crate::lint_table::GROUPS.contains(&"nonstandard_style"));
    }
}

/// Whether `d` (or an item around it) was written by a derive, attribute or built-in macro:
/// rustc reports no lints inside their output (the spans are `in_external_macro`). A
/// `macro_rules!` expansion is the user's code and is judged.
/// An item a built-in derive output (`#[derive(..)]` of a compiler derive).
pub fn derived(prog: &Program, d: DefId) -> bool {
    let def = prog.def(d);
    let pf = &prog.files[def.file as usize];
    let it = pf.ast.item(def.item);
    it.lo >= pf.src_len && matches!(pf.expansion_region_kind(it.lo), crate::parser::ExpnKind::Builtin)
}

pub fn generated(prog: &Program, d: DefId) -> bool {
    let mut cur = d;
    let mut guard = 0;
    while cur != NO_DEF && guard < 64 {
        guard += 1;
        let def = prog.def(cur);
        if matches!(def.kind, DefKind::Prim(_)) { return false; }
        if !matches!(def.kind, DefKind::Mod | DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy | DefKind::Variant | DefKind::Field | DefKind::MacroRules) {
            let pf = &prog.files[def.file as usize];
            let it = pf.ast.item(def.item);
            if it.lo >= pf.src_len && matches!(pf.expansion_region_kind(it.lo), crate::parser::ExpnKind::Builtin | crate::parser::ExpnKind::ExternalRules) { return true; }
        }
        cur = def.parent;
    }
    false
}

/// `#[rustc_diagnostic_item = "name"]` of a definition.
pub fn diagnostic_item(prog: &Program, d: DefId) -> Option<String> {
    let def = prog.def(d);
    if !matches!(def.kind, DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::Trait | DefKind::Fn | DefKind::AssocFn | DefKind::TypeAlias) { return None; }
    let ast = &prog.files[def.file as usize].ast;
    let p = prog.src(def.file);
    for a in ast.list(ast.item(def.item).attrs) {
        if attr_path(prog, def.file, a) != b"rustc_diagnostic_item" { continue; }
        let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
        let mut i = lo;
        while i < hi && crate::cfg::tok_str(p, i) != b"=" { i += 1; }
        if i + 1 < hi {
            let t = crate::cfg::tok_str(p, i + 1);
            return Some(String::from_utf8_lossy(t).trim_matches('"').to_string());
        }
    }
    None
}

/// Whether `d` is the standard library item with diagnostic name `name` (`Box`, `PhantomData`).
pub fn is_diagnostic_item(prog: &Program, d: DefId, name: &str) -> bool {
    prog.name(d) == name && diagnostic_item(prog, d).as_deref() == Some(name)
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&FULFILLED, Mutex::new(Vec::new()));
    reset(&ENABLED, AtomicBool::new(false));
    reset(&SINK, Mutex::new(Vec::new()));
}
