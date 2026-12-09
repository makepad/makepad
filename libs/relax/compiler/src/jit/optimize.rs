//! RIR optimisation: inlining rules, callee facts, the baseline pipeline and the O3 optimisation.

use super::*;

/// callee_attrs' answer for a callee without a clean verdict yet
pub(super) const NOT_INLINABLE_UNVERIFIED: &str = "not inlinable: unverified";

/// SPEC-V: callee `c`, refused as unverified code, waits for its verdict (its caller's body is
/// provisional, pending on it) unless that verdict is in and not clean: then it is never inlined
/// into verified code, a refusal as final as any other.
pub(super) fn verdict_awaited(u: &Unit, c: u32) -> bool {
    !matches!(u.verdict_state(c), Verdict::Failed(_) | Verdict::Unverifiable(_))
}

/// A candidate's attributes after its RIR was built for the caller: a callee found unverified by
/// that build (its first preparation reads its verdict) is left out pending its verdict, as one
/// found unverified before the build (`left`), never dropped from the body unrecorded.
pub(super) fn awaited_attrs(u: &Unit, c: u32, attrs: Result<u8, &'static str>, tier: usize, left: &mut Vec<u32>) -> Option<u8> {
    if attrs == Err(NOT_INLINABLE_UNVERIFIED) && verdict_awaited(u, c) {
        inline_state(tier, INLINE_LEFT_OUT);
        left.push(c);
    }
    attrs.ok()
}

/// Inline attributes of callee slot `c` for the inliner, or why it may not be inlined (a
/// why-tier note):
/// #[inline]/#[inline(always)], rule 4 (core instances made for a closure / fn item), and
/// with `core_hint` the implicit #[inline] of Relax core's functions (real std marks its
/// small methods #[inline]). User code only with `inline_all`.
///
/// `into_unverified`: the build is unverified code itself (an O3 build of an unverified body or of
/// a twin: never cached, rebuilt once verified): it may take in unverified callees too, and then
/// stays unverified (O3Assembled::unverified_in). A verified build never holds unverified code.
pub(super) fn callee_attrs(sb: &crate::sandbox::State, prog: &crate::program::Program, tcx: &crate::tcx::Tcx, fns: &crate::conc::AppendVec<FnEntry>, core_crate: u32, c: u32, inline_all: bool, core_hint: bool, into_unverified: bool) -> Result<u8, &'static str> {
    let options = &prog.session.clone().options;
    // a sandboxed module's code is never inlined into host code (it runs only as twins)
    if crate::sandbox::is_sandboxed_crate_key(sb, prog, &fns[c as usize].key) {
        return Err("not inlinable: sandboxed");
    }
    // SPEC-V: unverified code is inlined only into unverified code
    if !into_unverified && fns[c as usize].unverified.load(Ordering::Relaxed) {
        return Err(NOT_INLINABLE_UNVERIFIED);
    }
    // makepad inspect: an instrumented or pinned fn runs as its own code (a copy would run
    // unprobed, or at another tier than its pin)
    if crate::inspect::patches::no_inline(c) {
        return Err("not inlinable: probed or pinned");
    }
    // a live patch replaced it: a copy would always take its guard's slot call (set_patched)
    if fns[c as usize].patched.load(Ordering::Relaxed) {
        return Err("not inlinable: patched");
    }
    Ok(match &fns[c as usize].key {
        FnKey::Inst(d, args) => {
            let core = prog.def(*d).krate == core_crate;
            if !inline_all && !core {
                return Err("not inlinable: user code without inline_all");
            }
            if inline_never(prog, *d) {
                return Err("not inlinable: #[inline(never)]");
            }
            let src_attrs = inline_attrs(prog, *d);
            let mut a = src_attrs;
            // core's small fns (real std marks them #[inline]) and, at O3, user fns too:
            // LLVM inlines small same-crate fns by cost, #[inline] or not
            if core_hint && !nohint_env(options).map_or(false, |p| name_matches(&fns[c as usize].name, p)) {
                a |= relax_codegen::opt::ATTR_HINT;
            }
            let user_chain = !relax_backend::stats::opt_off(options, "-userchain")
                && src_attrs & relax_codegen::opt::ATTR_HINT != 0
                && src_attrs & relax_codegen::opt::ATTR_COLD_SRC == 0;
            if (core || user_chain) && args.iter().any(|t| has_closure(tcx, *t, 0)) {
                a |= relax_codegen::opt::ATTR_CHAIN;
            }
            if core && crate::simd::covered(options, &fns[c as usize].name) {
                a |= relax_codegen::opt::ATTR_ALWAYS;
            }
            a
        }
        // a closure body is usually called from the one adapter instance made for it; with
        // the core hint (O3) it inlines like #[inline]
        FnKey::Closure(..) if core_hint => relax_codegen::opt::ATTR_HINT,
        // drop glue at O3 as any other generated instance: rustc leaves drop_in_place unhinted
        // (Instance::requires_inline) and LLVM inlines it by cost like an unhinted same-crate fn.
        // Without it an enum's glue (Result<f32, E>: the error payload's drops on the Err arm)
        // inlined only through the hot-site rule, so any change in which round reached the site
        // left a per-element drop call (llm_host's `.map(Ok).collect::<Result<Vec<f32>, _>>()`)
        FnKey::Glue(..) if core_hint => relax_codegen::opt::ATTR_HINT,
        // shims (reify, fn pointer, vtable, closure-once, clone, fn-pointer address) are hinted:
        // rustc_codegen_llvm/src/attributes.rs:418 gives InlineAttr::Hint to every instance whose
        // InstanceKind::requires_inline (rustc_middle/src/ty/instance.rs:291), which every shim
        // kind Relax has does. Bottom-up, a shim's priced body holds the callee it forwards to,
        // and unhinted it stayed a call per element (ttf_parser's `FromData::parse` shim in
        // binary_search_by: 48% of text_shape_raster)
        FnKey::Shim(_) if core_hint => relax_codegen::opt::ATTR_HINT,
        FnKey::Shim(_) | FnKey::Glue(..) | FnKey::Closure(..) => 0,
        // SPEC-V: an unverified-mode twin is its base's body lowered as unverified code; unverified
        // code calls it where it passes `&mut` next to another pointer. Inlined into an unverified
        // build it is that same code (no `noalias`, its own calls still to twins), so it inlines as
        // its base would (rustc inlines the callee there: `set_material`'s 15 `set_uniform` calls).
        // The build holds it as unverified code (O3Assembled::unverified_in): a failed verdict of
        // the base builds it again. Never into verified code (which never calls twins).
        FnKey::Plain(b) if into_unverified => return callee_attrs(sb, prog, tcx, fns, core_crate, *b, inline_all, core_hint, true),
        // Sandbox and constant-evaluation twins are never inlined into anything.
        FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => return Err("not inlinable: twin"),
    })
}

/// Relax core's implicit #[inline] at O1: on while O3 is off (O1 is then the
/// only optimisation), off with O3 (hot functions get it there; cold code compiles
/// cheaper). RELAX_CORE_HINT=0/1 overrides.
pub(super) fn tier0_core_hint(options: &crate::options::Options, tier1: bool) -> bool {
    options.core_hint.unwrap_or(!tier1)
}

/// A closure or fn item among a type's arguments (iterator adapters, combinators made for a
/// closure: `Map<Filter<Iter<T>, {closure}>, {closure}>`, `Option::map::<_, {closure}>`).
pub(super) fn has_closure(tcx: &crate::tcx::Tcx, t: TyId, depth: u32) -> bool {
    use crate::types::TyKind;
    if depth > 4 {
        return false;
    }
    match tcx.tys.kind(t) {
        TyKind::Closure(..) | TyKind::FnDef(..) => true,
        TyKind::Adt(_, args, _) | TyKind::Tuple(args) => tcx.tys.list(*args).iter().any(|a| has_closure(tcx, *a, depth + 1)),
        TyKind::Ref(_, x, _) | TyKind::Ptr(_, x) | TyKind::Array(x, _) | TyKind::Slice(x) => has_closure(tcx, *x, depth + 1),
        _ => false,
    }
}

/// `#[inline(always)]` -> ATTR_ALWAYS, `#[inline]` -> ATTR_HINT; `#[inline(never)]` -> 0
/// (inline_never).
pub(crate) fn inline_attrs(prog: &crate::program::Program, d: DefId) -> u8 {
    let def = prog.def(d);
    let f = &prog.files[def.file as usize];
    let it = f.ast.item(def.item);
    let mut r = 0;
    for a in f.ast.list(it.attrs) {
        if a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "cold" {
            r |= relax_codegen::opt::ATTR_COLD_SRC;
        }
        if a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "inline" {
            if (a.toks.lo..a.toks.hi).any(|i| f.tok_text(i) == "never") {
                return 0;
            }
            r |= relax_codegen::opt::ATTR_HINT;
            for i in a.toks.lo..a.toks.hi {
                if f.tok_text(i) == "always" {
                    r |= relax_codegen::opt::ATTR_ALWAYS;
                }
            }
        }
    }
    r
}

/// The crate an O3 root is code of (rustc: the crate whose codegen units hold it): its fn's or,
/// for a closure or constant-evaluation twin, its parent's. None for other generated slots.
pub(super) fn slot_crate(prog: &crate::program::Program, fns: &crate::conc::AppendVec<FnEntry>, id: u32) -> Option<u32> {
    match &fns[id as usize].key {
        FnKey::Inst(d, _) => Some(prog.def(*d).krate),
        FnKey::Closure(_, _, parent) | FnKey::Ctfe(parent) => slot_crate(prog, fns, *parent),
        _ => None,
    }
}

/// O3: callee `c` is a body rustc --release has no copy of where `root` is compiled, so LLVM can
/// only call it: a non-generic, non-#[inline] fn of another crate (no LTO: lto = "off"). rustc's
/// cross_crate_inlinable (rustc_mir_transform/src/cross_crate_inline.rs) still makes small leaves
/// inlinable across crates (no calls, no unwinding, <= 100 statements): ATTR_XCRATE keeps only
/// those and bodies no bigger than the call. Such a callee also loses the implicit #[inline]
/// (callee_attrs' O3 core_hint) that stands for LLVM's same-crate cost-based inlining. (DrawVars::set_uniform, 139 instructions, was
/// inlined at all 14 sites of ModelDraw::set_material: 18 KB against rustc's 2 KB, spilling.)
/// RELAX_OPT=-xcrate turns it off (A/B).
pub(super) fn xcrate_unavailable(prog: &crate::program::Program, fns: &crate::conc::AppendVec<FnEntry>, core_crate: u32, root: u32, c: u32) -> bool {
    let FnKey::Inst(d, args) = &fns[c as usize].key else { return false };
    let k = prog.def(*d).krate;
    k != core_crate && args.is_empty() && slot_crate(prog, fns, root).is_some_and(|r| r != k)
        && inline_attrs(prog, *d) == 0 && !relax_backend::stats::opt_off(&prog.session.options, "-xcrate")
}

/// `#[inline(never)]`: never inlined (rustc's inliner refuses InlineAttr::Never).
pub(crate) fn inline_never(prog: &crate::program::Program, d: DefId) -> bool {
    let def = prog.def(d);
    let f = &prog.files[def.file as usize];
    let it = f.ast.item(def.item);
    f.ast.list(it.attrs).iter().any(|a| a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "inline" && (a.toks.lo..a.toks.hi).any(|i| f.tok_text(i) == "never"))
}

/// A function on cold paths (speculation skips it and the blocks that call it): `#[cold]`
/// (rustc's attribute: the slow paths of Vec / HashMap growth, panics), diverging (returns
/// `!`), or a panic / failure / formatting function by name.
pub(super) fn is_cold_fn(u: &Unit, c: u32) -> bool {
    if let FnKey::Inst(d, _) = &u.fns[c as usize].key {
        if is_cold_def(&u.prog, &u.tcx, *d) {
            return true;
        }
    }
    is_cold_name(&u.fns[c as usize].name)
}

/// `#[cold]` or diverging (is_cold_fn).
pub(super) fn is_cold_def(prog: &Program, tcx: &Tcx, d: DefId) -> bool {
    let def = prog.def(d);
    let f = &prog.files[def.file as usize];
    let it = f.ast.item(def.item);
    f.ast.list(it.attrs).iter().any(|a| a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "cold")
        || tcx.fn_sig(prog, d).map_or(false, |s| s.ret == tcx.tys.never)
}

/// A panic / failure / formatting function by name (is_cold_fn).
pub(super) fn is_cold_name(n: &str) -> bool {
    n.contains("panic") || n.contains("_failed") || n.contains("::fmt") || n.contains("fmt::") || n.contains("abort")
}

/// Source tokens up to which a callee's RIR is built so it can be considered for inlining;
/// #[inline] callees up to INLINE_HINT_SRC_TOKS; RELAX_INLINE_SRC overrides the first.
pub(super) const INLINE_SRC_TOKS_DEFAULT: u32 = 100;

/// with O3 on, O1 prepares only the most obvious callees (hot code gets more there)
pub(super) const INLINE_SRC_TOKS_WITH_TIER1: u32 = 60;

/// O3 builds callees up to this size for inlining
pub(super) const TIER1_SRC_TOKS: u32 = 300;

pub(super) const INLINE_HINT_SRC_TOKS: u32 = 200;

/// The `#[relax(..)]` level (relax-attr) of slot `id`'s fn, on the fn itself or on its impl
/// block: 2 = O2, 3 = O3, 4 = O3 always; 0 = none. Closures follow their enclosing fn; Relax core
/// fns called by marked code, and slots found hot (o2_hot), are O2 (hot_hint).
pub(super) fn relax_level(u: &Unit, id: u32) -> u8 {
    if matches!(u.fns[id as usize].key, FnKey::Ctfe(_)) { return 0; }
    let l = relax_mark(u, id);
    if l == 0 && u.fns[id as usize].hot_hint.load(Ordering::Relaxed) {
        return 2;
    }
    l
}

pub(super) fn relax_mark(u: &Unit, id: u32) -> u8 {
    let d = match &u.fns[id as usize].key {
        FnKey::Inst(d, _) => *d,
        FnKey::Closure(_, _, parent) if *parent != id && (*parent as usize) < u.fns.len() => return relax_level(u, *parent),
        _ => return 0,
    };
    relax_def_mark(u, d, |parent| relax_attr_level(u, parent))
}

pub(super) fn relax_level_memo(u: &Unit, id: u32, memo: &mut crate::fxhash::HashMap<DefId, u8>) -> u8 {
    if matches!(u.fns[id as usize].key, FnKey::Ctfe(_)) { return 0; }
    let mark = relax_mark_memo(u, id, memo);
    if mark == 0 && u.fns[id as usize].hot_hint.load(Ordering::Relaxed) { 2 } else { mark }
}

pub(super) fn relax_mark_memo(u: &Unit, id: u32, memo: &mut crate::fxhash::HashMap<DefId, u8>) -> u8 {
    let d = match &u.fns[id as usize].key {
        FnKey::Inst(d, _) => *d,
        FnKey::Closure(_, _, parent) if *parent != id && (*parent as usize) < u.fns.len() => return relax_level_memo(u, *parent, memo),
        _ => return 0,
    };
    if let Some(&level) = memo.get(&d) { return level; }
    let level = relax_def_mark(u, d, |parent| *memo.entry(parent).or_insert_with(|| relax_attr_level(u, parent)));
    memo.insert(d, level);
    level
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lower_slice_range_and_ref_field_fold_chunks_exact_and_iter_mut_nonnull() {
        isolated_test!(lower_slice_range_and_ref_field_fold_chunks_exact_and_iter_mut_nonnull);
        use relax_backend::rir::{Callee, Cond, Inst};
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let session = std::sync::Arc::new(crate::Session::default());
        let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/nonnull_pointers.rs");
        let (prog, core, app) = crate::load_with_std(&session, source, "nonnull_pointers", true).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut unit = Unit::new(prog, tcx, core);
        let up = &mut *unit as *mut Unit;
        unsafe { UNIT = up };
        let names = ["chunk_heads", "increment_field", "raw_field_nonzero"];
        let (ids, entry) = crate::owner::call(crate::owner::Class::Program, || {
            let slot = |name| crate::cache::tests::slot(&unit, app, name);
            (names.map(slot), unit.entry(slot("chunks_and_field_projections")))
        });
        unsafe { call_jit(up, entry, 0) }.unwrap_or_else(|e| panic!("{}", e.message));
        for (name, id) in names.into_iter().zip(ids) {
            let rir = unsafe { export_o3_rir(up, id) }.expect("projection gets O3 RIR");
            let insts = || rir.blocks.iter().flat_map(|b| &b.insts);
            let null_check = insts().any(|i| matches!(i, Inst::ICmpI(Cond::Ne | Cond::Eq, _, _, _, 0)));
            assert_eq!(null_check, name == "raw_field_nonzero", "{name}\n{}", rir.dump());
            assert!(!insts().any(|i| matches!(i, Inst::Call(Callee::Fn(id), ..)
                if unit.fns[*id as usize].name.ends_with("::next"))), "{name}: iterator inlined");
        }
    }

    #[test]
    fn relax_level_memo_matches_unmemoized_across_impl_and_fn_attrs() {
        isolated_test!(relax_level_memo_matches_unmemoized_across_impl_and_fn_attrs);
        let dir = std::env::temp_dir().join(format!("relax-mark-memo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.rs"), r#"#![no_std]
            fn plain() {}
            #[relax(O2)] fn two<T>(x: T) -> T { x }
            #[relax(O3)] fn three() { let _ = || 7; }
            struct S;
            #[relax(O2)] impl S { fn inherited() {} #[relax(O3)] fn overridden() {} }
        "#).unwrap();
        let (u, krates) = crate::cache::tests::unit_over(&dir, &[("app", &[])]);
        let slot = |name| crate::cache::tests::slot(&u, krates["app"], name);
        let def = |name| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
        let plain = slot("plain");
        let three = slot("three");
        let parent = def("three");
        let expr = crate::program::closure_exprs(&u.prog, parent)[0];
        let closure = u.fn_id(FnKey::Closure(u.prog.def(parent).file, expr, three));
        let ctfe = u.fn_id(FnKey::Ctfe(three));
        u.fns[ctfe as usize].hot_hint.store(true, Ordering::Relaxed);
        let two = |t| u.fn_id(FnKey::Inst(def("two"), vec![t]));
        let mut memo = crate::fxhash::HashMap::default();
        let check = |id, expected, memo: &mut crate::fxhash::HashMap<DefId, u8>| {
            assert_eq!(relax_level(&u, id), expected, "{}", u.fns[id as usize].name);
            assert_eq!(relax_level_memo(&u, id, memo), expected);
        };
        for (id, level) in [(plain, 0), (three, 3), (slot("inherited"), 2), (slot("overridden"), 3), (closure, 3), (ctfe, 0)] {
            check(id, level, &mut memo);
        }
        u.fns[plain as usize].hot_hint.store(true, Ordering::Relaxed);
        check(plain, 2, &mut memo);
        let (a, b) = (two(u.tcx.tys.u8_), two(u.tcx.tys.bool_));
        assert_ne!(a, b);
        check(a, 2, &mut memo);
        let cached = memo.len();
        check(b, 2, &mut memo);
        assert_eq!(memo.len(), cached);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

fn relax_def_mark(u: &Unit, d: DefId, impl_level: impl FnOnce(DefId) -> u8) -> u8 {
    let def = u.prog.def(d);
    if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) {
        return 0;
    }
    let mut l = relax_attr_level(u, d);
    if l == 0 && def.parent.0 != u32::MAX && (def.parent.0 as usize) < u.prog.defs.len() && u.prog.def(def.parent).kind == DefKind::Impl {
        l = impl_level(def.parent);
    }
    l
}

fn relax_attr_level(u: &Unit, d: DefId) -> u8 {
    let def = u.prog.def(d);
    let f = &u.prog.files[def.file as usize];
    let text = |k: usize| f.tok_text(k as u32).to_string();
    for a in f.ast.list(f.ast.item(def.item).attrs) {
        let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
        if hi > lo + 1 && f.tok_text(lo as u32) == "relax" {
            if let Some(l) = crate::builtins::relax_level_toks(&text, &f.toks, lo + 1, hi) { return l; }
        }
    }
    0
}

/// Whether slot `id`'s fn (or its impl block) carries `#[relax(keep_reachable)]`.
pub fn keep_reachable(u: &Unit, id: u32) -> bool {
    let d = match &u.fns[id as usize].key {
        FnKey::Inst(d, _) => *d,
        _ => return false,
    };
    let def = u.prog.def(d);
    if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) {
        return false;
    }
    let marked = |d: DefId| -> bool {
        let def = u.prog.def(d);
        let f = &u.prog.files[def.file as usize];
        let text = |k: usize| f.tok_text(k as u32).to_string();
        f.ast.list(f.ast.item(def.item).attrs).iter().any(|a| {
            let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
            hi > lo + 1 && f.tok_text(lo as u32) == "relax" && crate::builtins::relax_keep_toks(&text, &f.toks, lo + 1, hi)
        })
    };
    marked(d) || (def.parent.0 != u32::MAX && (def.parent.0 as usize) < u.prog.defs.len() && u.prog.def(def.parent).kind == DefKind::Impl && marked(def.parent))
}

/// The RIR a wasm export emits for slot `id`, built even if tracing never called
/// it. Shipping uses normal O1; explicit block mode retains its captured tier.
pub unsafe fn export_rir(up: *mut Unit, id: u32, optimized: bool) -> Result<relax_backend::rir::Func, String> {
    if matches!((&*up).fns[id as usize].key, FnKey::Ctfe(_)) {
        return Err("a constant-evaluation twin cannot be exported".into());
    }
    // Shipping is an AOT consumer: even a cold, baseline-only trace body needs
    // normal O1 inlining, constant propagation and DCE before its edges are read.
    // Normal upgrades inline candidates too; it never specializes from trace hits.
    if optimized && !(&*up).verdict_clean(id) {
        // A captured body's RIR may have been retired while its lazy verdict
        // became stale as more modules loaded. Export cannot defer the upgrade
        // to a future frame: run the existing synchronous check-before-run gate.
        let mut owner = id;
        while let FnKey::Closure(_, _, parent) = (&*up).fns[owner as usize].key {
            owner = parent;
        }
        if let Some(error) = (&mut *up).refused_by_check(owner) { return Err(error); }
    }
    if optimized || (&*up).fns[id as usize].rir.is_none() {
        // RELAX_WASM_EXPORT_FULL=0: shipping bodies as the trace's O1 (A/B)
        let full = optimized && crate::wasm_export::full_o1();
        let was = EXPORT_FULL.with(|c| c.replace(full));
        let r = build_rir_mode(up, id, if optimized { RirMode::Normal } else { RirMode::Tier0 });
        EXPORT_FULL.with(|c| c.set(was));
        r?;
    }
    // RELAX_WASM_EXPORT_O3: which shipping bodies take the JIT's O3 pipeline: `hot`
    // (default: the slots the trace ran at O3 and the O3 crates' own code, if the run's CPU
    // samples put them in the hot set: wasm_export::sampled_hot), `all`, `0` (none: normal O1 only)
    let o3 = optimized && match crate::wasm_export::o3_policy() {
        crate::wasm_export::O3Policy::Off => false,
        crate::wasm_export::O3Policy::All => true,
        crate::wasm_export::O3Policy::Hot => (trace_o3(&*up, id) || crate::wasm_export::o3_crate(&*up, id)) && crate::wasm_export::sampled_hot(id),
    };
    // the closure's first pass ships O1 everywhere and notes the O3 candidates: their O3 builds
    // wait until every shipped body is lowered (wasm_export::keep_closure), so the inliner's
    // single-caller rule sees the module's references, not the trace's (a 74 KB parser step
    // copied into its one traced caller while two O1 callers kept calling it)
    let o3 = o3 && !crate::wasm_export::defer_o3(id);
    let o3_body = if o3 { export_o3_rir(up, id) } else { None };
    let shipped_o3 = o3_body.is_some();
    if shipped_o3 {
        crate::wasm_export::note_o3_body(id);
    }
    let u = &*up;
    let session = u.prog.session.clone();
    let rir = u.fns[id as usize].rir.clone().ok_or("no RIR for this slot")?;
    // a cold slot ships its size-first build (wasm_export::take_size_first)
    let size_first = if optimized && !shipped_o3 { crate::wasm_export::take_size_first(id, trace_o3(u, id)) } else { None };
    let mut f = match (o3_body, size_first) {
        (Some(f), _) => f,
        (None, Some(sf)) => tier0_codegen_rir(&session.options, &sf, u.opt.fold, u.opt.layout).into_owned(),
        (None, None) => tier0_codegen_rir(&session.options, &rir, u.opt.fold, u.opt.layout).into_owned(),
    };
    if optimized {
        // Instrumentation is not program semantics. Remove it before the final
        // simplification, so unused addresses and constant branches cannot seed
        // the shipping closure. This exact body is also the emitted body.
        crate::wasm_export::prepare_shipping(u, &mut f);
        let ro = Some(relax_backend::passes::RoReader::new(crate::wasm_export::ro_read, up as usize));
        relax_backend::passes::simplify(&session.options, &mut f, ro, true, true);
        while crate::wasm_export::shipping_fn_addresses(u, &mut f) {
            relax_backend::passes::simplify(&session.options, &mut f, ro, true, true);
        }
        // an O1 body ships as the module's only code for it: the O3 folds that only remove
        // code -- compares the value ranges decide (bounds checks of a loop's own index, a
        // check a dominating one implies), compares of small value sets, adjacent constant
        // stores merged -- run on it too
        // (LLVM -Oz runs its correlated value propagation and InstCombine everywhere)
        if !shipped_o3 && crate::wasm_export::o1_folds() {
            if relax_codegen::ranges::fold_ranges(&session.options, &mut f) {
                relax_backend::passes::simplify(&session.options, &mut f, ro, true, true);
            }
            if relax_codegen::opt::fold_small_sets(&mut f) {
                relax_backend::passes::simplify(&session.options, &mut f, ro, true, true);
            }
            // constant stores side by side (zeroed fields, a tag and its payload's zeros): fewer, wider stores
            relax_codegen::loops::merge_stores(&session.options, &mut f);
        }
        relax_backend::passes::live_dce(&mut f);
        relax_backend::passes::dce(&mut f);
        // DCE ignores unreachable blocks; relayout physically removes them so
        // neither the linker nor the closure sees their residual instructions.
        relax_backend::passes::relayout(&mut f);
        f.verify().map_err(|e| format!("shipping RIR: {e}"))?;
        // RELAX_DUMP_SHIP=<name suffix | ~text>: the shipping RIR (what the module emits)
        if let Some(w) = dump_ship() {
            if dump_rir_match(&f.name, w) {
                eprintln!("shipping {}", f.dump());
            }
        }
    }
    Ok(f)
}

pub(super) const EXPORT_O3_TAKEN: &str = "wasm export: O3 RIR taken";

/// Answers for the callees of tail-shaped invokes -- the call's results go straight to the Ret
/// and its unwind edge only aborts: an `extern "C"` body's cannot-unwind guard.
/// A callee known not to unwind makes the invoke a plain call, which the back end then makes a
/// sibling call (relax_backend::tail): LLVM's FunctionAttrs nounwind + invoke-to-call, which is
/// what keeps a threaded interpreter of `extern "C"` handlers (makepad_stitch) in constant stack.
/// A callee and the warm callees it reaches (depth-limited) get their RIR built for the answer, as
/// inline candidates do (the call runs right before this body returns): the answer depends on
/// the source, not on what happened to be compiled first. Every answer consulted, transitively,
/// becomes a nounwind input of the body (store_rir notes them, the cache certifies them).
/// Recursive and unbuildable callees are false, and so is any panic path; a callee whose body
/// cannot be had complete now is false too, and goes to `unknown` (rir_for_fact).
pub(super) unsafe fn tail_nounwind_facts(up: *mut Unit, f: &relax_backend::rir::Func, unknown: &std::cell::RefCell<Vec<u32>>) -> Vec<(u32, bool)> {
    use relax_backend::rir::{Callee, Inst, Term};
    let mut facts = Vec::new();
    for b in &f.blocks {
        let Term::Invoke(n, pad) = b.term else { continue };
        let Some(Inst::Call(Callee::Fn(c), _, rets)) = b.insts.last() else { continue };
        if !terminates(f, pad) || !relax_backend::tail::returns_results(f, n as usize, 0, rets) {
            continue;
        }
        known_nounwind(up, *c, 3, unknown, &mut facts);
    }
    facts.sort_unstable();
    facts
}

/// Index a completed inline snapshot. Duplicate slot IDs resolve to the first body.
pub(super) fn snap_index(snap: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)]) -> crate::fxhash::HashMap<u32, usize> {
    let mut index = crate::fxhash::HashMap::default();
    for (i, entry) in snap.iter().enumerate() {
        index.entry(entry.0).or_insert(i);
    }
    index
}

/// For a C ABI body with a call in tail position: which of the calls that pass it a frame address
/// keep no copy of it (`Func::nocapture`; codegen opt::param_nocapture over the callee's RIR,
/// built for the answer as for tail_nounwind_facts, depth-limited) -- a frame address that
/// reaches no callee but these does not stop the sibling call (LLVM: nocapture from
/// FunctionAttrs, or the call inlined away). The bodies read are dependencies of this one.
pub(super) unsafe fn tail_nocapture_facts(up: *mut Unit, id: u32, func: &mut relax_backend::rir::Func, mode: RirMode, snap: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)], nounwind: &[(u32, bool)], inline: bool, unknown: &std::cell::RefCell<Vec<u32>>) {
    use relax_backend::rir::Callee;
    use relax_backend::tail::Escape;
    // (C ABI bodies only: a chain of `extern "C"` handlers needs its sibling calls for its
    // stack to stay bounded; other bodies keep their frames, without the builds this asks for)
    if func.cabi.is_none() || relax_backend::tail::tail_shaped(func, &relax_backend::regalloc::reachable(func)).is_empty() {
        return;
    }
    // the calls the back end sees: with the inline candidates inlined, as optimize_rir does
    let mut inl = func.clone();
    let f = &mut inl;
    if inline && !snap.is_empty() {
        let options = &(&*up).prog.session.options;
        let snap_ix = snap_index(snap);
        let get = |c: u32| snap_ix.get(&c).map(|&i| (std::sync::Arc::as_ptr(&snap[i].1), snap[i].2));
        let lim = if mode == RirMode::Baseline { relax_codegen::opt::InlineLimits::baseline() } else { o1_inline_limits(options, &f.name) };
        relax_codegen::opt::inline_calls(options, f, id, &get, &|c| nounwind.iter().any(|x| x.0 == c && x.1), &lim);
    }
    relax_codegen::opt::demote_invokes(f, &|c| nounwind.iter().any(|x| x.0 == c && x.1));
    let reach = relax_backend::regalloc::reachable(f);
    let targets = relax_backend::tail::tail_shaped(f, &reach);
    if targets.is_empty() {
        return;
    }
    let (mut memo, mut reads) = (Vec::new(), Vec::new());
    // a call that returns the address it got makes its result one: ask again with what is known
    for _ in 0..4 {
        let d = relax_backend::tail::frame_derived(f, &reach);
        let asks = relax_backend::tail::escapes(f, &reach, &d, &targets);
        if asks.contains(&Escape::Other) {
            return;
        }
        let mut new = false;
        for e in asks {
            let Escape::Arg(c, k) = e else { continue };
            if f.nocapture.iter().any(|x| x.0 == c && x.1 as usize == k) {
                continue;
            }
            let r = match &c {
                Callee::Fn(x) => known_nocapture(up, *x, k, 3, &|c| rir_for_fact(up, c, unknown), &mut memo, &mut reads),
                Callee::Host(s) => host_nocapture(&*up, *s).then_some((false, None)),
                _ => None,
            };
            let Some((returns, ext)) = r else {
                // an escape is left: no sibling call here, the other answers are not needed
                return;
            };
            f.nocapture.push((c, k as u32, returns, ext));
            new = true;
        }
        if !new {
            reads.sort_unstable();
            reads.dedup();
            note_fact_reads(&mut *up, id, reads);
            func.nocapture = std::mem::take(&mut f.nocapture);
            return;
        }
    }
}

/// Runtime entries that keep no copy of their pointer arguments.
pub(super) fn host_nocapture(u: &Unit, s: relax_backend::rir::Sym) -> bool {
    [u.rs.memcpy, u.rs.memmove, u.rs.memset, u.rs.str_eq].iter().any(|x| x.id == s.id)
}

/// Whether callee `c` keeps no copy of its pointer argument `k` (Some: and whether it may return
/// it, and the bytes it touches through it -- `Extent`), from its RIR (`rir`; None: not known, it
/// may), calls it passes the pointer to asked in turn `depth` deep. The bodies read go to `reads`
/// (dependencies of the asking body).
pub(super) unsafe fn known_nocapture(up: *mut Unit, c: u32, k: usize, depth: u32, rir: &dyn Fn(u32) -> Option<std::sync::Arc<relax_backend::rir::Func>>, memo: &mut Vec<(u32, usize, Option<(bool, relax_backend::rir::Extent)>)>, reads: &mut Vec<u32>) -> Option<(bool, relax_backend::rir::Extent)> {
    if let Some(&(_, _, v)) = memo.iter().find(|x| x.0 == c && x.1 == k) {
        return v;
    }
    // asked while its own answer is open (recursion): it may keep it
    memo.push((c, k, None));
    let v = match rir(c) {
        Some(r) => {
            reads.push(c);
            let memo_c = std::cell::RefCell::new(std::mem::take(memo));
            let reads_c = std::cell::RefCell::new(std::mem::take(reads));
            let v = relax_codegen::opt::param_escape(&r, k, &|c2, k2| match c2 {
                relax_backend::rir::Callee::Fn(x) if depth > 0 => known_nocapture(up, *x, k2, depth - 1, rir, &mut memo_c.borrow_mut(), &mut reads_c.borrow_mut()),
                relax_backend::rir::Callee::Host(s) => host_nocapture(&*up, *s).then_some((false, None)),
                _ => None,
            });
            *memo = memo_c.into_inner();
            *reads = reads_c.into_inner();
            v
        }
        None => None,
    };
    if let Some(e) = memo.iter_mut().find(|x| x.0 == c && x.1 == k) {
        e.2 = v;
    }
    v
}

// ---- O3 nocapture answers from flattened bodies
//
// `known_nocapture` reads a callee's body as lowered. A collection's cold growth path hands its
// fields on through small helpers that return them (`Vec::raw_parts_mut` stores the three
// addresses into its result buffer, which reads as a capture) and runs deeper than it follows:
// `grow_one -> do_reserve_and_handle -> raw_reserve_or_abort -> raw_reserve -> raw_grow_to`.
// Left unanswered, a push loop keeps the Vec's pointer, length and capacity in memory
// (codegen's promote_borrowed_loop_slot needs every borrow of the header answered). So the
// questions left are asked of the callee's body with its callees inlined and the temporaries
// forwarded away, as LLVM infers attributes after inlining.

/// Questions one O3 build answers this way at most (the rest stay unanswered: the calls then
/// capture, as before), the calls followed from a callee, the bodies looked at, the largest
/// body inlined into one being flattened, the largest callee asked about (a cold path's wrapper
/// is a couple of dozen instructions at most; asking about every callee of a large program took a quarter of
/// its O3 back-end CPU, nearly all of it on large callees that answered nothing) and the size a
/// body being flattened stops growing at.
pub(super) const FLAT_ASKS: usize = 32;

pub(super) const FLAT_CALLEE_INSTS: usize = 32;

pub(super) const FLAT_MAX_INSTS: usize = 600;

pub(super) const FLAT_DEPTH: u32 = 6;

pub(super) const FLAT_BODIES: usize = 128;

pub(super) const FLAT_INLINE_INSTS: usize = 200;

pub(super) type FlatBodies = HashMap<u32, std::sync::Arc<relax_backend::rir::Func>>;

/// An earlier build's answer: the live-patch epoch, every body it read by (slot, stamp; 0: the
/// slot had none), and whether the parameter may be returned (None: it may be kept).
pub(super) struct FlatAnswer {
    pub(super) epoch: u64,
    pub(super) reads: Vec<(u32, u128)>,
    pub(super) answer: Option<bool>,
}

/// The questions for `flat_nocapture`: every integer parameter of the small callees `asks` names
/// (FLAT_CALLEE_INSTS) that `answered` leaves open, FLAT_ASKS at most. (A callee handed one frame address is asked about
/// all its parameters: the caller derives the others from calls the snapshot has not inlined yet,
/// as `extend`'s reserve takes the three addresses `raw_parts_mut` returned.)
pub(super) fn o3_flat_asks(asks: &[(u32, u32)], answered: &[(relax_backend::rir::Callee, u32, bool, relax_backend::rir::Extent)], bodies: &FlatBodies) -> Vec<(u32, u32)> {
    use relax_backend::rir::{Callee, Cls};
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for &(c, _) in asks {
        if seen.contains(&c) {
            continue;
        }
        seen.push(c);
        let Some(f) = bodies.get(&c).filter(|f| relax_codegen::opt::inst_count(f) <= FLAT_CALLEE_INSTS) else { continue };
        for (k, p) in f.params.iter().enumerate() {
            let k = k as u32;
            if f.vregs[p.0 as usize] != Cls::I || answered.iter().any(|x| x.0 == Callee::Fn(c) && x.1 == k) {
                continue;
            }
            if out.len() == FLAT_ASKS {
                return out;
            }
            out.push((c, k));
        }
    }
    out
}

/// Answers about parameters from flattened bodies, over the bodies one build collected. Pure (off
/// the owner).
pub(super) struct Flat<'a> {
    pub(super) options: &'a crate::options::Options,
    pub(super) ro: Option<relax_backend::passes::RoReader>,
    /// the runtime entries that keep no copy of their pointer arguments (symbol ids)
    pub(super) hosts: [u32; 4],
    pub(super) bodies: &'a FlatBodies,
    /// each callee flattened, with the slots whose bodies went in
    pub(super) flat: HashMap<u32, Option<std::rc::Rc<(relax_backend::rir::Func, Vec<u32>)>>>,
    /// this build's answers with the slots each read
    pub(super) answers: HashMap<(u32, u32), (Option<bool>, Vec<u32>)>,
}

impl Flat<'_> {
    /// Callee `c`'s body with its callees inlined and the copies through its own slots forwarded.
    pub(super) fn flatten(&mut self, c: u32) -> Option<std::rc::Rc<(relax_backend::rir::Func, Vec<u32>)>> {
        if let Some(f) = self.flat.get(&c) {
            return f.clone();
        }
        let made = self.bodies.get(&c).map(|body| {
            compile_checkpoint();
            let (options, ro, bodies) = (self.options, self.ro, self.bodies);
            let mut f = (**body).clone();
            f.baseline = false;
            let mut read = vec![c];
            let get = |x: u32| bodies.get(&x).map(|b| (std::sync::Arc::as_ptr(b), if relax_codegen::opt::inst_count(b) <= FLAT_INLINE_INSTS { relax_codegen::opt::ATTR_ALWAYS } else { 0 }));
            let mut limits = relax_codegen::opt::InlineLimits::tier1();
            limits.ordered = false;
            for _ in 0..FLAT_DEPTH {
                let inlined = relax_codegen::opt::inline_calls(options, &mut f, c, &get, &|_| false, &limits);
                read.extend(inlined.iter().map(|x| x.0));
                relax_backend::passes::simplify(options, &mut f, ro, true, true);
                for _ in 0..3 {
                    let changed = relax_codegen::opt::forward_const_slots(&mut f, ro)
                        | relax_codegen::opt::forward_slot_copies(&mut f)
                        | relax_codegen::opt::forward_slot_dests(&mut f)
                        | relax_codegen::opt::forward_slot_loads(&mut f)
                        | relax_backend::passes::sroa(&mut f);
                    if !changed {
                        break;
                    }
                    relax_backend::passes::live_dce(&mut f);
                    relax_backend::passes::simplify(options, &mut f, ro, true, true);
                }
                if inlined.is_empty() || relax_codegen::opt::inst_count(&f) > FLAT_MAX_INSTS {
                    break;
                }
            }
            read.sort_unstable();
            read.dedup();
            std::rc::Rc::new((f, read))
        });
        self.flat.insert(c, made.clone());
        made
    }

    /// Whether callee `c` keeps no copy of its pointer parameter `k` (Some: and whether it may
    /// return it), calls it passes it on to asked in turn `depth` deep; the slots read go to
    /// `reads`.
    pub(super) fn answer(&mut self, c: u32, k: u32, depth: u32, reads: &mut Vec<u32>) -> Option<bool> {
        if let Some((v, r)) = self.answers.get(&(c, k)) {
            reads.extend_from_slice(r);
            return *v;
        }
        // asked while its own answer is open (recursion): it may keep it
        self.answers.insert((c, k), (None, vec![c]));
        let mut own = vec![c];
        let v = self.flatten(c).and_then(|flat| {
            own.extend_from_slice(&flat.1);
            let hosts = self.hosts;
            let me = std::cell::RefCell::new((&mut *self, &mut own));
            relax_codegen::opt::param_escape(&flat.0, k as usize, &|c2, k2| match c2 {
                relax_backend::rir::Callee::Fn(x) if depth > 0 => {
                    let (me, own) = &mut *me.borrow_mut();
                    me.answer(*x, k2 as u32, depth - 1, own).map(|returns| (returns, None))
                }
                relax_backend::rir::Callee::Host(s) => hosts.contains(&s.id).then_some((false, None)),
                _ => None,
            }).map(|(returns, _)| returns)
        });
        own.sort_unstable();
        own.dedup();
        reads.extend_from_slice(&own);
        self.answers.insert((c, k), (v, own));
        v
    }

    /// `answer` for a question of the build's own: an earlier build's where every body it read is
    /// still the one it read.
    pub(super) fn ask(&mut self, c: u32, k: u32, reads: &mut Vec<u32>) -> Option<bool> {
        let epoch = PATCH_EPOCH.load(Ordering::SeqCst);
        let bodies = self.bodies;
        let stamp = |x: u32| bodies.get(&x).map_or(0, |b| stamp_of(x, b));
        let kept = FLAT_NOCAP.lock().unwrap_or_else(|e| e.into_inner()).get(&(c, k)).map(|a| (a.epoch, a.reads.clone(), a.answer));
        if let Some((_, read, answer)) = kept.filter(|a| a.0 == epoch && a.1.iter().all(|&(x, s)| stamp(x) == s)) {
            FLAT_STATS[2].fetch_add(1, Ordering::Relaxed);
            reads.extend(read.iter().map(|x| x.0));
            return answer;
        }
        let mut read = Vec::new();
        let answer = self.answer(c, k, FLAT_DEPTH, &mut read);
        read.sort_unstable();
        read.dedup();
        let stamped: Vec<(u32, u128)> = read.iter().map(|&x| (x, stamp(x))).collect();
        reads.extend_from_slice(&read);
        crate::zone_alloc::kept_with(|| {
            FLAT_NOCAP.lock().unwrap_or_else(|e| e.into_inner()).insert((c, k), FlatAnswer { epoch, reads: stamped.clone(), answer });
        });
        answer
    }
}

/// The facts `flat_nocapture` finds for `asks` over `bodies`, and the slots they were read from.
/// The bytes such a call touches are not claimed (`Extent` None: anywhere).
pub(super) fn flat_nocapture(options: &crate::options::Options, ro: Option<relax_backend::passes::RoReader>, hosts: [u32; 4], bodies: &FlatBodies, asks: &[(u32, u32)]) -> (Vec<(relax_backend::rir::Callee, u32, bool, relax_backend::rir::Extent)>, Vec<u32>) {
    let mut flat = Flat { options, ro, hosts, bodies, flat: HashMap::new(), answers: HashMap::new() };
    let (mut facts, mut reads) = (Vec::new(), Vec::new());
    for &(c, k) in asks {
        FLAT_STATS[0].fetch_add(1, Ordering::Relaxed);
        if let Some(returns) = flat.ask(c, k, &mut reads) {
            FLAT_STATS[1].fetch_add(1, Ordering::Relaxed);
            facts.push((relax_backend::rir::Callee::Fn(c), k, returns, None));
        }
    }
    reads.sort_unstable();
    reads.dedup();
    (facts, reads)
}

/// The bodies `flat_nocapture` may read for `asks`: the callees named and what they call,
/// FLAT_DEPTH deep, FLAT_BODIES at most (a publish: nothing is built here). Second: callees among
/// them with no RIR.
pub(super) unsafe fn o3_flat_bodies(up: *mut Unit, asks: &[(u32, u32)]) -> (FlatBodies, Vec<u32>) {
    use relax_backend::rir::{Callee, Inst};
    let u = &*up;
    let (mut bodies, mut missing) = (FlatBodies::new(), Vec::new());
    let mut level: Vec<u32> = asks.iter().map(|x| x.0).collect();
    for _ in 0..=FLAT_DEPTH {
        let mut next = Vec::new();
        for c in level {
            if bodies.len() == FLAT_BODIES || (c as usize) >= u.fns.len() || bodies.contains_key(&c) || matches!(u.fns[c as usize].key, FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) {
                continue;
            }
            let e = &u.fns[c as usize];
            match &e.rir {
                Some(r) => {
                    next.extend(r.blocks.iter().flat_map(|b| &b.insts).filter_map(|i| match i {
                        Inst::Call(Callee::Fn(x), _, _) => Some(*x),
                        _ => None,
                    }));
                    bodies.insert(c, r.clone());
                }
                None => {
                    if e.build_err.is_none() && !e.building && !missing.contains(&c) {
                        missing.push(c);
                    }
                }
            }
        }
        level = next;
    }
    (bodies, missing)
}

/// O3: the facts for the questions `answered` leaves open, from flattened bodies; the bodies read
/// are noted as `id`'s dependencies. Off the owner but for two publishes.
pub(super) unsafe fn o3_flat_nocapture(up: *mut Unit, id: u32, options: &crate::options::Options, asks: &[(u32, u32)], answered: &[(relax_backend::rir::Callee, u32, bool, relax_backend::rir::Extent)]) -> Vec<(relax_backend::rir::Callee, u32, bool, relax_backend::rir::Extent)> {
    // (only callees with a question left open)
    let open: Vec<(u32, u32)> = asks.iter().copied().filter(|&(c, k)| !answered.iter().any(|x| x.0 == relax_backend::rir::Callee::Fn(c) && x.1 == k)).collect();
    if open.is_empty() {
        return Vec::new();
    }
    // (a large callee is not asked about: nothing is collected or built for it)
    let open: Vec<(u32, u32)> = owner::publish(|| {
        let u = &*up;
        open.into_iter().filter(|&(c, _)| (c as usize) >= u.fns.len() || u.fns[c as usize].rir.as_ref().is_none_or(|r| relax_codegen::opt::inst_count(r) <= FLAT_CALLEE_INSTS)).collect()
    });
    if open.is_empty() {
        return Vec::new();
    }
    let collect = || owner::publish(|| {
        let u = &*up;
        let hosts = [u.rs.memcpy.id, u.rs.memmove.id, u.rs.memset.id, u.rs.str_eq.id];
        (o3_flat_bodies(up, &open), hosts, u.ro_reader())
    });
    let ((mut bodies, missing), mut hosts, mut ro) = collect();
    if !missing.is_empty() && !owner::is_owner() {
        build_off_owner(up, &missing.iter().map(|&c| (c, RirMode::Tier0)).collect::<Vec<_>>());
        let again = collect();
        (bodies, hosts, ro) = (again.0 .0, again.1, again.2);
    }
    let t0 = cpu_ns();
    let asks = o3_flat_asks(&open, answered, &bodies);
    // a pass that fails on a body it was not given by the pipeline costs the answers, not the build
    let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| flat_nocapture(options, ro, hosts, &bodies, &asks)));
    FLAT_STATS[3].fetch_add(cpu_ns() - t0, Ordering::Relaxed);
    let Ok((facts, reads)) = found else { return Vec::new() };
    owner::publish(|| note_fact_reads(&mut *up, id, reads));
    facts
}

/// O3: the calls of a build's root and inline candidates that pass a pointer from a parameter or
/// a stack slot (callee, argument index), callees the snapshot cannot inline: the questions
/// for `o3_nocapture_facts`. Pure (off the owner).
pub(super) fn o3_nocapture_asks(root: &relax_backend::rir::Func, snap: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)]) -> Vec<(u32, u32)> {
    use relax_backend::rir::{Callee, Inst, IOp};
    let mut asks: Vec<(u32, u32)> = Vec::new();
    for f in std::iter::once(root).chain(snap.iter().map(|x| &*x.1)) {
        let mut ptr = vec![false; f.vregs.len()];
        for p in &f.params {
            ptr[p.0 as usize] = true;
        }
        let mut grew = true;
        while grew {
            grew = false;
            for i in f.blocks.iter().flat_map(|b| &b.insts) {
                let d = match i {
                    Inst::SlotAddr(d, _) => *d,
                    Inst::Mov(d, x) | Inst::IBinI(IOp::Add, _, d, x, _) if ptr[x.0 as usize] => *d,
                    _ => continue,
                };
                if !ptr[d.0 as usize] {
                    ptr[d.0 as usize] = true;
                    grew = true;
                }
            }
        }
        for i in f.blocks.iter().flat_map(|b| &b.insts) {
            if let Inst::Call(Callee::Fn(c), args, _) = i {
                if snap.iter().any(|x| x.0 == *c) {
                    continue;
                }
                for (k, a) in args.iter().enumerate() {
                    if ptr[a.0 as usize] && !asks.contains(&(*c, k as u32)) {
                        asks.push((*c, k as u32));
                    }
                }
            }
        }
    }
    asks
}

/// What is known of the runtime's own functions a body calls (`Callee::Host`), for
/// `summarize_body`: the float remainders are pure functions; `str_eq` reads the two strings and
/// answers 0 or 1; the memory functions write, and none of them keeps a pointer or unwinds.
pub(super) fn host_ip_summary(rs: &RtSyms, sym: relax_backend::rir::Sym) -> relax_backend::rir::IpSummary {
    use relax_backend::rir::*;
    if sym.id == rs.fmod.id || sym.id == rs.fmodf.id {
        IpSummary { flags: IP_VALID | IP_PURE | IP_READONLY | IP_NOUNWIND | IP_WILLRETURN | IP_SPECULATABLE, ..IpSummary::UNKNOWN }
    } else if sym.id == rs.str_eq.id {
        IpSummary { flags: IP_VALID | IP_READONLY | IP_NOUNWIND | IP_WILLRETURN | IP_HAS_RANGE, ret_bytes: 1, _pad: 0, nocapture_mask: 0b1111, ret_lo: 0, ret_hi: 1 }
    } else if sym.id == rs.memcpy.id || sym.id == rs.memmove.id || sym.id == rs.memset.id {
        IpSummary { flags: IP_VALID | IP_NOUNWIND | IP_WILLRETURN, nocapture_mask: 0b0111, ..IpSummary::UNKNOWN }
    } else {
        IpSummary::UNKNOWN
    }
}

/// How far below an O3 build's kept calls `collect_ip_summaries` reads bodies: a callee further
/// down is unknown.
pub(super) const IP_SUMMARY_DEPTH: u32 = 6;
/// A call cycle of more slots than this gets no facts (each round of its fixpoint summarises
/// every member).
pub(super) const IP_SUMMARY_SCC_MAX: usize = 16;
/// The callees without RIR an O3 build has built for their summaries, per round.
pub(super) const IP_SUMMARY_MAX_BUILD: usize = 16;

/// O3: the direct callees (`Callee::Fn`) of the build's root and of its inline candidates
/// (sorted, each once): the calls the build may keep, whose summaries it asks for.
pub(super) fn ip_summary_asks(root: &relax_backend::rir::Func, snap: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)]) -> Vec<u32> {
    let mut asks: Vec<u32> = Vec::new();
    for f in std::iter::once(root).chain(snap.iter().map(|x| &*x.1)) {
        ip_callees(f, &mut asks);
    }
    asks.sort_unstable();
    asks.dedup();
    asks
}

fn ip_callees(f: &relax_backend::rir::Func, out: &mut Vec<u32>) {
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        if let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), ..) = i {
            out.push(*c);
        }
    }
}

/// What `ip_summary_take` read under the owner for one collection.
pub(super) struct IpTake {
    /// the bodies to summarise: (slot, its RIR, its direct callees), in the order they were
    /// reached from the asks
    nodes: Vec<(u32, std::sync::Arc<relax_backend::rir::Func>, Vec<u32>)>,
    /// the summaries the table already held for slots the asks or the nodes name
    known: crate::fxhash::HashMap<u32, relax_backend::rir::IpSummary>,
    /// asked slots that ran (they have code) but have no RIR to read
    missing: Vec<u32>,
    /// the table's generation when it was read (`IpSummaryTable::generation`)
    generation: u64,
}

/// The first publish of a collection: the summaries the table has for `asks`, and the RIR of
/// every slot within `IP_SUMMARY_DEPTH` calls of them that has none yet.
/// SPEC-V and the sandbox: a twin (`FnKey::Plain` / `Sandbox` / `Ctfe`), a slot whose verdict is
/// pending (`unverified`) and a body that calls twins (`plain_calls`) are never read: unknown.
unsafe fn ip_summary_take(up: *mut Unit, asks: &[u32]) -> IpTake {
    let u = &*up;
    let mut t = IpTake { nodes: Vec::new(), known: Default::default(), missing: Vec::new(), generation: u.ip_summaries.generation() };
    let mut seen: crate::fxhash::HashSet<u32> = Default::default();
    let mut level: Vec<u32> = asks.iter().copied().filter(|&c| seen.insert(c)).collect();
    for depth in 0..IP_SUMMARY_DEPTH {
        let mut next = Vec::new();
        for c in level {
            if let Some(s) = u.ip_summaries.get(c) {
                t.known.insert(c, s);
                continue;
            }
            if c as usize >= u.fns.len() {
                continue;
            }
            let e = &u.fns[c as usize];
            if matches!(e.key, FnKey::Plain(_) | FnKey::Sandbox(_) | FnKey::Ctfe(_)) || e.unverified.load(Ordering::Relaxed) {
                continue;
            }
            match &e.rir {
                Some(r) if !r.plain_calls => {
                    let mut callees = Vec::new();
                    ip_callees(r, &mut callees);
                    callees.sort_unstable();
                    callees.dedup();
                    next.extend(callees.iter().copied().filter(|&d| seen.insert(d)));
                    t.nodes.push((c, r.clone(), callees));
                }
                Some(_) => {}
                None => {
                    if depth == 0 && e.compiled && e.build_err.is_none() && !e.building {
                        t.missing.push(c);
                    }
                }
            }
        }
        level = next;
    }
    // (the slots first reached past the depth: only a summary the table already has)
    for c in level {
        if let Some(s) = u.ip_summaries.get(c) {
            t.known.insert(c, s);
        }
    }
    t
}

/// The summaries of a take's bodies, callees first (off the owner: nothing of the unit is read
/// but its runtime symbols). Per slot: its summary and the callees whose summary gave it a fact.
/// A call cycle (a strongly connected component of the take's bodies) is solved as one: every
/// member starts with every fact a cycle can have (pure, readonly, nounwind, each parameter
/// uncaptured) and loses what its body, read with the others' current facts, does not show,
/// until nothing changes -- each round only clears bits, so it ends, and a fixed number of
/// rounds would not do (in A -> B -> C -> A with a store in C, C loses readonly in the first
/// round, B in the second, A in the third). No member of a cycle is known to return, so none is
/// willreturn or speculatable, and none gets a fact about its result. A cycle of more than
/// `IP_SUMMARY_SCC_MAX` slots gets no fact.
pub(super) fn ip_summary_solve(rs: &RtSyms, t: &IpTake) -> Vec<(u32, relax_backend::rir::IpSummary, Vec<u32>)> {
    use relax_backend::rir::*;
    let n = t.nodes.len();
    let ix: crate::fxhash::HashMap<u32, usize> = t.nodes.iter().enumerate().map(|(k, x)| (x.0, k)).collect();
    // Tarjan's components, iteratively (a call chain is as long as the take): they come out
    // callees first
    let mut index = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut on = vec![false; n];
    let (mut stack, mut next, mut sccs): (Vec<usize>, usize, Vec<Vec<usize>>) = (Vec::new(), 0, Vec::new());
    for root in 0..n {
        if index[root] != usize::MAX {
            continue;
        }
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        while let Some(&(v, k)) = work.last() {
            if k == 0 {
                index[v] = next;
                low[v] = next;
                next += 1;
                stack.push(v);
                on[v] = true;
            }
            let callees = &t.nodes[v].2;
            if let Some(w) = callees[k..].iter().enumerate().find_map(|(j, d)| ix.get(d).map(|&w| (k + j, w))) {
                work.last_mut().unwrap().1 = w.0 + 1;
                if index[w.1] == usize::MAX {
                    work.push((w.1, 0));
                } else if on[w.1] {
                    low[v] = low[v].min(index[w.1]);
                }
                continue;
            }
            work.pop();
            if let Some(&(p, _)) = work.last() {
                low[p] = low[p].min(low[v]);
            }
            if low[v] == index[v] {
                let mut scc = Vec::new();
                loop {
                    let w = stack.pop().unwrap();
                    on[w] = false;
                    scc.push(w);
                    if w == v {
                        break;
                    }
                }
                scc.reverse();
                sccs.push(scc);
            }
        }
    }
    let mut done: crate::fxhash::HashMap<u32, IpSummary> = Default::default();
    let summarise = |v: usize, sub: &dyn Fn(u32) -> IpSummary| -> IpSummary {
        let f = &t.nodes[v].1;
        relax_codegen::opt::summarize_body(f, sub, &|h| host_ip_summary(rs, h), &|d| sub(d).is_nounwind() || f.nounwind_inputs.iter().any(|&(x, yes)| x == d && yes))
    };
    const CYCLE: u16 = IP_VALID | IP_PURE | IP_READONLY | IP_NOUNWIND;
    for scc in &sccs {
        let cyclic = scc.len() > 1 || t.nodes[scc[0]].2.contains(&t.nodes[scc[0]].0);
        let settled = |d: u32| done.get(&d).or_else(|| t.known.get(&d)).copied().unwrap_or(IpSummary::UNKNOWN);
        let mut cur: Vec<IpSummary> = Vec::with_capacity(scc.len());
        if !cyclic {
            cur.push(summarise(scc[0], &settled));
        } else if scc.len() > IP_SUMMARY_SCC_MAX {
            cur.resize(scc.len(), IpSummary { flags: IP_VALID, ..IpSummary::UNKNOWN });
        } else {
            cur.resize(scc.len(), IpSummary { flags: CYCLE, nocapture_mask: u32::MAX, ..IpSummary::UNKNOWN });
            loop {
                let mut changed = false;
                for (k, &v) in scc.iter().enumerate() {
                    let s = {
                        let sub = |d: u32| match scc.iter().position(|&m| t.nodes[m].0 == d) {
                            Some(m) => cur[m],
                            None => settled(d),
                        };
                        summarise(v, &sub)
                    };
                    let s = IpSummary { flags: s.flags & cur[k].flags & CYCLE, nocapture_mask: s.nocapture_mask & cur[k].nocapture_mask, ..IpSummary::UNKNOWN };
                    if s != cur[k] {
                        cur[k] = s;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        for (k, &v) in scc.iter().enumerate() {
            done.insert(t.nodes[v].0, cur[k]);
        }
    }
    t.nodes
        .iter()
        .map(|(c, f, callees)| {
            let s = done[c];
            let lookup = |d: u32| done.get(&d).or_else(|| t.known.get(&d)).copied().unwrap_or(IpSummary::UNKNOWN);
            // (a callee without a fact gave none: whatever this summary says holds whatever it does)
            let mut inputs: Vec<u32> = if s.has_facts() { callees.iter().copied().filter(|&d| d != *c && lookup(d).has_facts()).collect() } else { Vec::new() };
            // (nounwind also stands on the callees the body's own build found unable to unwind,
            // `summarise`: one of them may have no summary here, and is an input all the same)
            if s.is_nounwind() {
                inputs.extend(f.nounwind_inputs.iter().filter(|x| x.1 && x.0 != *c).map(|x| x.0));
                inputs.sort_unstable();
                inputs.dedup();
            }
            (*c, s, inputs)
        })
        .collect()
}

/// O3: the summaries (`Func::call_summaries`, sorted by slot, only those with a fact) of the
/// direct callees `asks`, from the unit's table and, for the slots it has none of, from their
/// RIR and their callees' (`ip_summary_take`, `ip_summary_solve`), which the table then keeps.
/// The second result: the bodies those summaries stand on (the callees themselves and every
/// body behind their summaries, `IpSummaryTable::closure`), for the caller to record as its
/// build's dependencies (`DepGraph::ip_summary`, `body_deps`) when it keeps the code. The third:
/// asked slots that have code but no RIR (the caller builds them off the owner and asks again).
/// Two short publishes with the summarising between them, off the owner. A live patch between
/// the two (it clears the table: `IpSummaryTable::generation`) leaves the table as the patch
/// cleared it and this build without summaries: what was read came from the old text.
/// Cost: a table read per asked slot; per slot without a summary, one `summarize_body` (a cycle
/// of k slots: at most k + 1 rounds of k).
pub(super) unsafe fn collect_ip_summaries(up: *mut Unit, asks: &[u32]) -> (Vec<(u32, relax_backend::rir::IpSummary)>, Vec<u32>, Vec<u32>) {
    if asks.is_empty() {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let take = owner::publish(|| ip_summary_take(up, asks));
    let solved = if take.nodes.is_empty() { Vec::new() } else { ip_summary_solve(&(&*up).rs, &take) };
    owner::publish(|| {
        let u = &*up;
        if u.ip_summaries.generation() != take.generation {
            return (Vec::new(), Vec::new(), Vec::new());
        }
        // a slot that became unverified meanwhile (`Unit::install`, D3 under --check-first) is
        // built again with run-time checks the body read here lacks: its summary is not kept,
        // nor one that stood on it
        let unverified = |c: u32| u.fns[c as usize].unverified.load(Ordering::Relaxed);
        let mut stale: Vec<u32> = solved.iter().map(|x| x.0).filter(|&c| unverified(c)).collect();
        if !stale.is_empty() {
            while let Some(c) = solved.iter().map(|x| x.0).find(|c| !stale.contains(c) && solved.iter().any(|x| x.0 == *c && x.2.iter().any(|d| stale.contains(d)))) {
                stale.push(c);
            }
        }
        for (c, s, inputs) in &solved {
            if stale.contains(c) {
                continue;
            }
            // (a slot whose RIR was replaced meanwhile keeps its summary: the same source, read
            // from the body it had)
            u.ip_summaries.set(*c, *s);
            u.ip_summaries.note_inputs(*c, inputs);
        }
        let mut sums = Vec::new();
        for &c in asks {
            if stale.contains(&c) || unverified(c) {
                continue;
            }
            let s = solved.iter().find(|x| x.0 == c).map(|x| x.1).or_else(|| take.known.get(&c).copied());
            if let Some(s) = s.filter(|s| s.has_facts()) {
                sums.push((c, s));
            }
        }
        let deps = u.ip_summaries.closure(sums.iter().map(|x| x.0));
        (sums, deps, take.missing.clone())
    })
}

/// O3: the nocapture facts (`Func::nocapture`) of `asks` from the RIR the slots have (a publish:
/// nothing is built here), the bodies they were read from noted as `id`'s dependencies. The
/// second result: callees whose RIR the answers needed and that have none (the caller builds
/// them off the owner and asks again). coalesce_slot_copies joins the slots handed only to such
/// calls (reconcile's entries reached Arc::drop_slow, which never runs, on the cold path of an
/// `Option<Arc>` field; LLVM knows it nocapture from FunctionAttrs).
pub(super) unsafe fn o3_nocapture_facts(up: *mut Unit, id: u32, asks: &[(u32, u32)]) -> (Vec<(relax_backend::rir::Callee, u32, bool, relax_backend::rir::Extent)>, Vec<u32>) {
    let missing = std::cell::RefCell::new(Vec::new());
    let have = |c: u32| -> Option<std::sync::Arc<relax_backend::rir::Func>> {
        let u = &*up;
        if (c as usize) >= u.fns.len() || matches!(u.fns[c as usize].key, FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) {
            return None;
        }
        let e = &u.fns[c as usize];
        match &e.rir {
            Some(r) => Some(r.clone()),
            None => {
                if e.build_err.is_none() && !e.building && !missing.borrow().contains(&c) {
                    missing.borrow_mut().push(c);
                }
                None
            }
        }
    };
    let (mut memo, mut reads) = (Vec::new(), Vec::new());
    let mut facts = Vec::new();
    for &(c, k) in asks {
        if let Some((returns, ext)) = known_nocapture(up, c, k as usize, 3, &have, &mut memo, &mut reads) {
            facts.push((relax_backend::rir::Callee::Fn(c), k, returns, ext));
        }
    }
    reads.sort_unstable();
    reads.dedup();
    note_fact_reads(&mut *up, id, reads);
    (facts, missing.into_inner())
}

/// Callee `c`'s body for a fact about it: its normal body N(c), the one a caller below O2 inlines
/// (never a baseline or unverified lowering, nor an O2 build's full body: an answer must not
/// depend on which of them was built first), built if needed as an inline candidate's is
/// (waiting for one in flight, never re-entering one being built on this request). None: it has
/// none (a build error, open on the owner's stack). A normal body that cannot be had now (its
/// verdict pending: None) or is provisional itself goes to `unknown`: the asking body is
/// provisional (Func::pending), and completes once the slot is final.
pub(super) unsafe fn rir_for_fact(up: *mut Unit, c: u32, unknown: &std::cell::RefCell<Vec<u32>>) -> Option<std::sync::Arc<relax_backend::rir::Func>> {
    if (c as usize) >= (&*up).fns.len() || matches!((&*up).fns[c as usize].key, FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) {
        return None;
    }
    let stale = |e: &FnEntry| e.rir.as_ref().is_none_or(|r| upgradable(r)) || needs_normal(e);
    let e = &(&*up).fns[c as usize];
    if e.build_err.is_some() {
        return None;
    }
    if stale(e) && e.inflight.load(Ordering::Acquire) {
        wait_inflight(up, c);
    }
    let e = &(&*up).fns[c as usize];
    // (an ancestor of a build tree's take is open as one being built here is: tree_open)
    let open = e.building || tree_open(c);
    if e.rir.is_none() && open {
        // open in an earlier request lower on the owner's stack: this build depends on that timing
        if e.building && !open_here(c) {
            TAINTED.with(|t| t.set(true));
        }
        return None;
    }
    if stale(e) && !open {
        // inside a build tree's take it is asked for (tree_ask), as an inline candidate is: built
        // first by the take's thread, in its own takes (build_rir_mode builds no normal body
        // beside a full one for an O2 build: nothing to ask)
        let would = (e.rir.as_ref().is_none_or(|r| upgradable(r)) || !o2_build()) && tree_askable(&*up, c, false);
        let how = if e.rir.is_none() { HOW_NEW } else if e.rir.as_ref().is_some_and(|r| upgradable(r)) { HOW_UP } else { HOW_BESIDE };
        match if would { tree_ask(c, how) } else { TREE_OUT } {
            TREE_OUT => {
                let _w = BuildWhy::enter(2);
                if build_rir_mode(up, c, RirMode::Normal).is_err() && (&*up).fns[c as usize].rir.is_none() {
                    return None;
                }
            }
            TREE_LEFT => {
                unknown.borrow_mut().push(c);
                return None;
            }
            TREE_ASKED => return None,
            _ => {}
        }
    }
    let r = inline_body(&(&*up).fns[c as usize]).cloned();
    match r {
        Some(r) if !upgradable(&r) => {
            if !r.pending.is_empty() {
                unknown.borrow_mut().push(c);
            }
            Some(r)
        }
        Some(_) => {
            unknown.borrow_mut().push(c);
            None
        }
        None => None,
    }
}

/// Whether unwind pad `b` aborts (rustc's UnwindAction::Terminate: the cannot-unwind guard of a
/// nounwind ABI body, a call that must not unwind) rather than running cleanups and resuming.
pub(super) fn terminates(f: &relax_backend::rir::Func, mut b: u32) -> bool {
    use relax_backend::rir::Term;
    for _ in 0..8 {
        let blk = &f.blocks[b as usize];
        match blk.term {
            Term::Unreachable => return true,
            Term::Jump(t) if blk.insts.is_empty() => b = t,
            _ => return false,
        }
    }
    false
}

pub(super) unsafe fn known_nounwind(up: *mut Unit, c: u32, depth: u32, unknown: &std::cell::RefCell<Vec<u32>>, facts: &mut Vec<(u32, bool)>) -> bool {
    use relax_backend::rir::{Callee, Inst, Term};
    if let Some(&(_, v)) = facts.iter().find(|x| x.0 == c) {
        return v;
    }
    // asked while its own answer is open (recursion): false
    facts.push((c, false));
    let v = 'v: {
        let Some(r) = rir_for_fact(up, c, unknown) else { break 'v false };
        let reach = relax_backend::regalloc::reachable(&r);
        let cold = cold_blocks(&*up, &r);
        // first what needs no callee: a Resume, a call that may unwind, any call on a panic path
        let mut fns = Vec::new();
        for (bi, b) in r.blocks.iter().enumerate() {
            if !reach[bi] {
                continue;
            }
            if matches!(b.term, Term::Resume) {
                break 'v false;
            }
            let n = b.insts.len();
            for (k, i) in b.insts.iter().enumerate() {
                let Inst::Call(callee, _, _) = i else { continue };
                if k + 1 == n && matches!(b.term, Term::Invoke(..)) {
                    continue;
                }
                match callee {
                    Callee::Fn(x) if !cold[bi] && depth > 0 => fns.push(*x),
                    _ if relax_codegen::opt::may_unwind(callee, &|x| r.nounwind_inputs.iter().any(|f| f.0 == x && f.1)) => break 'v false,
                    _ => {}
                }
            }
        }
        for x in fns {
            if !known_nounwind(up, x, depth - 1, unknown, facts) {
                break 'v false;
            }
        }
        true
    };
    if let Some(e) = facts.iter_mut().find(|x| x.0 == c) {
        e.1 = v;
    }
    v
}

/// Callee `c` calls caller `id` back (recursion: derived impls of mutually recursive types, drop
/// glue, `Box<T>::clone` of a `T` holding a `Box<T>`). Neither is inlined into the other, whichever
/// is built first: before, the one built inside the other's open build left its caller out
/// ("own-open") and the other inlined it, so O1 code followed the compile order (counter:
/// PartialEq::eq of ScriptPodTypeData inlined ScriptPodTy's in 2 of 8 runs; cache verify gate,
/// gc::mark_transient_bodies; a 3-cycle `T::clone` -> `U::clone` -> `Box<T>::clone`, test suite
/// verify). The way back is followed through the lowered bodies' direct calls (FnEntry::calls) of
/// the callees a caller of this tier prepares as inline candidates by their source
/// (cycle_member): a cycle of candidates is built through, so each of its members is lowered by
/// the time its callers decide, in every compile order.
pub(super) fn inline_cycle(u: &Unit, id: u32, c: u32, full: bool) -> bool {
    if u.fns[c as usize].calls.contains(&id) {
        return true;
    }
    let mut seen = vec![c];
    let mut todo = vec![c];
    while let Some(x) = todo.pop() {
        for &y in u.fns[x as usize].calls.iter() {
            if y == id {
                return true;
            }
            if !seen.contains(&y) && cycle_member(u, y, full) {
                seen.push(y);
                todo.push(y);
            }
        }
    }
    false
}

/// A callee a caller of this tier prepares as an inline candidate by its source alone (the
/// preparation's source_wanted without the verdict): the path of an inline cycle (inline_cycle).
pub(super) fn cycle_member(u: &Unit, c: u32, full: bool) -> bool {
    match u.fns[c as usize].key {
        FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => false,
        FnKey::Glue(..) => true,
        _ => inline_source_wanted(u, c, full),
    }
}

/// Replays the captured back ends `reps` times; prints the best rep's cpu ms, per 1k fns
/// and by function size (instructions entering the pipeline).
pub unsafe fn backend_bench(up: *mut Unit) {
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let reps: usize = std::env::var("RELAX_BACKEND_BENCH").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let fns = std::mem::take(&mut *BENCH_CAPTURE.lock().unwrap());
    if fns.is_empty() {
        return;
    }
    let u = &*up;
    let full = !TIER1_ENABLED.load(Ordering::Relaxed);
    let env = x64::Env { slots: u.env.slots, tls_key: u.env.tls_key, tls_slow: u.env.tls_slow, resume: u.env.resume, opt_regs: full, syms: u.env.syms, sym_class: u.env.sym_class, near: u.env.near };
    let bucket = |f: &relax_backend::rir::Func| -> usize {
        match f.blocks.iter().map(|b| b.insts.len()).sum::<usize>() {
            0..=15 => 0,
            16..=63 => 1,
            64..=255 => 2,
            256..=1023 => 3,
            _ => 4,
        }
    };
    // RELAX_BACKEND_BENCH_SIZE=lo-hi: only functions entering with lo..hi instructions
    let range: (usize, usize) = std::env::var("RELAX_BACKEND_BENCH_SIZE").ok().and_then(|v| {
        let (a, b) = v.split_once('-')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    }).unwrap_or((0, usize::MAX));
    let fns: Vec<_> = fns.into_iter().filter(|x| (range.0..range.1).contains(&x.0.blocks.iter().map(|b| b.insts.len()).sum::<usize>())).collect();
    let mut best: Option<(u64, u64, [u64; 5], [u64; 5])> = None;
    for _ in 0..reps {
        let (mut opt_ns, mut cg_ns, mut by, mut cnt) = (0u64, 0u64, [0u64; 5], [0u64; 5]);
        for (f0, cfg, ro, relayout) in &fns {
            let k = bucket(f0);
            let t0 = cpu_ns();
            let mut f = f0.clone();
            opt_pipeline(options, &mut f, *ro, cfg, *relayout, full, &|c| f0.nounwind_inputs.iter().find(|x| x.0 == c).is_some_and(|x| x.1));
            if cfg.fold {
                relax_backend::passes::addr_modes(&mut f);
            }
            if cfg.layout && *relayout {
                relax_backend::passes::rotate_loops(&mut f);
            }
            let t1 = cpu_ns();
            let _ = relax_codegen::native::compile(options, &f, &env);
            let t2 = cpu_ns();
            opt_ns += t1 - t0;
            cg_ns += t2 - t1;
            by[k] += t2 - t0;
            cnt[k] += 1;
        }
        if best.map_or(true, |b| opt_ns + cg_ns < b.0 + b.1) {
            best = Some((opt_ns, cg_ns, by, cnt));
        }
    }
    let (o, c, by, cnt) = best.unwrap();
    let n = fns.len() as f64;
    eprintln!(
        "relax check: back end replay ({} fns, best of {}): opt {:.0} ms + codegen {:.0} ms = {:.0} ms, {:.1} ms per 1k fns; by entering size (<16,<64,<256,<1k,more) ms {:?} fns {:?}",
        fns.len(),
        reps,
        o as f64 / 1e6,
        c as f64 / 1e6,
        (o + c) as f64 / 1e6,
        (o + c) as f64 / 1e6 / n * 1000.0,
        by.iter().map(|x| x / 1_000_000).collect::<Vec<_>>(),
        cnt
    );
}

pub(super) fn optimize_rir(options: &crate::options::Options, id: u32, prep: Prep) -> Result<(relax_backend::rir::Func, Vec<(u32, usize)>), String> {
    // owner time by site (run summary): the O1 optimisation a request ran on the owner
    if !owner::is_owner() {
        return optimize_rir_inner(options, id, prep);
    }
    let t0 = cpu_ns();
    let r = optimize_rir_inner(options, id, prep);
    owner::note_owner_opt(cpu_ns().saturating_sub(t0));
    r
}

/// A body's pending slots after its inlining (Func::pending): the candidates its preparation left
/// out for a pending verdict, and the candidates whose own body was provisional, inlined or not
/// (the inliner's choice is made from that body: a complete one can be priced otherwise), whose
/// completion comes first (complete_provisional). (A nounwind answer taken from a provisional
/// body is recorded with its value: an input of the record as it is.)
pub(super) fn note_provisional_candidates(func: &mut relax_backend::rir::Func, callees: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)]) {
    let before = func.pending.len();
    for (c, body, _) in callees {
        if !body.pending.is_empty() && !func.pending.contains(c) {
            func.pending.push(*c);
        }
    }
    if func.pending.len() != before {
        func.pending.sort_unstable();
    }
}

/// A deferred inline candidate's back-end result, stored under the lock afterwards.
pub(super) type Deferred = (u32, Result<(relax_backend::rir::Func, Vec<(u32, usize)>), String>);

/// optimize_rir after optimising the deferred inline candidates (bottom-up), which then
/// inline like candidates that were ready. Their results come back for store_rir.
pub(super) fn optimize_tree(options: &crate::options::Options, id: u32, mut prep: Prep, done: &mut Vec<Deferred>) -> Result<(relax_backend::rir::Func, Vec<(u32, usize)>), String> {
    compile_checkpoint();
    let _cost = relax_codegen::fncost::Record::ensure(id, 0, "ahead");
    relax_codegen::fncost::size(true, &prep.func);
    let _cost_opt = relax_codegen::fncost::phase(4);
    let _mem = crate::memstat::tag(crate::memstat::Tag::Opt);
    for (c, attrs, p) in std::mem::take(&mut prep.deferred) {
        match optimize_tree(options, c, p, done) {
            Ok((f, inl)) => {
                if let Some(a) = attrs {
                    let f = std::sync::Arc::new(f);
                    prep.callees.push((c, f.clone(), a));
                    done.push((c, Ok(((*f).clone(), inl))));
                } else {
                    done.push((c, Ok((f, inl))));
                }
            }
            Err(e) => done.push((c, Err(e))),
        }
    }
    optimize_rir(options, id, prep)
}

/// Slots of a preparation's deferred candidates (marked in flight while off the lock).
pub(super) fn deferred_slots(prep: &Prep, out: &mut Vec<u32>) {
    for (c, _, p) in &prep.deferred {
        out.push(*c);
        deferred_slots(p, out);
    }
}

/// (instrument) FnEntry::rir_from: the slot's own build; a build beside another slot's O1 build (a
/// pipelined caller's deferred candidate, a compile batch's candidate); a tier-up's (an O2 or O3
/// preparation's candidates, the slot's own O2 or verified O1 build)
pub(crate) const RIR_OWN: u8 = 0;

pub(crate) const RIR_BESIDE: u8 = 1;

pub(crate) const RIR_TIER_UP: u8 = 2;

pub(super) const INLINE_STATE_NAMES: [&str; 10] = ["raw lowering", "unverified lowering", "O2", "own build", "built beside an O1 build", "built by a tier-up", "built for this caller", "left out (verdict pending)", "normal beside an O2 body", "left out (normal body open)"];

pub(super) const INLINE_BUILT_HERE: usize = 6;

pub(super) const INLINE_LEFT_OUT: usize = 7;

pub(super) const INLINE_BESIDE_FULL: usize = 8;

pub(super) const INLINE_OPEN: usize = 9;

pub(super) fn inline_state(caller: usize, state: usize) {
    INLINE_STATE[caller * INLINE_STATE_NAMES.len() + state].fetch_add(1, Ordering::Relaxed);
}

/// The INLINE_STATE_NAMES index of slot `f`'s RIR `r`
pub(super) fn rir_state(f: &FnEntry, r: &relax_backend::rir::Func) -> usize {
    if r.baseline {
        0
    } else if r.plain_calls || !r.withheld_noalias.is_empty() {
        1
    } else if r.full {
        2
    } else {
        3 + f.rir_from as usize
    }
}

pub(crate) fn inline_state_summary() -> String {
    let n = INLINE_STATE_NAMES.len();
    INLINE_STATE_NAMES.iter().enumerate().filter_map(|(i, name)| {
        let v: Vec<u64> = (0..3).map(|t| INLINE_STATE[t * n + i].load(Ordering::Relaxed)).collect();
        v.iter().any(|x| *x > 0).then(|| format!("{} {}/{}/{}", name, v[0], v[1], v[2]))
    }).collect::<Vec<_>>().join(", ")
}

/// Records an optimised RIR (under the lock): inlining links, stats, the slot's RIR, and which
/// build stored it (`from`: RIR_OWN / RIR_BESIDE / RIR_TIER_UP).
pub(super) unsafe fn store_rir(up: *mut Unit, id: u32, func: relax_backend::rir::Func, inlined: Vec<(u32, usize)>, opt_ns: u64, from: u8) {
    let u = &mut *up;
    note_body_deps(u, id, inlined.iter().map(|x| x.0).chain(func.nounwind_inputs.iter().filter(|x| x.1).map(|x| x.0)));
    u.fact_deps.record_inlined(id, inlined.iter().map(|x| x.0));
    u.fact_deps.record_nounwind(id, func.nounwind_inputs.iter().filter(|x| x.1).map(|x| x.0));
    // (a stored body that carries callee summaries stands on the bodies behind them, as the O3
    // build that reads them does: tier_up.rs)
    if !func.call_summaries.is_empty() {
        let deps = u.ip_summaries.closure(func.call_summaries.iter().map(|x| x.0));
        u.fact_deps.record_ip_summary(id, deps.iter().copied());
        note_body_deps(u, id, deps.into_iter());
    }
    for (c, rule) in inlined {
        u.exec_event(c, "inline");
        if let Some(w) = debug_env().1.as_deref() {
            if u.fns[c as usize].name.contains(w) {
                eprintln!("inlined {} into {}", u.fns[c as usize].name, u.fns[id as usize].name);
            }
        }
        u.stats.inline_rules[rule] += 1;
        note_inlined_copy(u, c, id);
    }
    u.stats.opt_ns += opt_ns;
    u.stats.rir_insts += relax_codegen::opt::inst_count(&func) as u64;
    let beside = beside_full(u.fns[id as usize].rir.as_deref(), &func);
    let tainted = TAINTED.with(|t| t.get());
    // a provisional body waits for its completion build; one that replaces a provisional body
    // may complete those that took it in
    let provisional = !func.pending.is_empty() && !tainted;
    let completed = func.pending.is_empty() && inline_body(&u.fns[id as usize]).is_some_and(|r| !r.pending.is_empty());
    if provisional {
        PROVISIONAL_COUNT[0].fetch_add(1, Ordering::Relaxed);
        crate::zone_alloc::kept_with(|| {
            let mut g = PROVISIONAL.lock().unwrap_or_else(|e| e.into_inner());
            match g.iter_mut().find(|x| x.0 == up as usize && x.1 == id) {
                Some(x) => x.2 = func.pending.clone(),
                None => g.push((up as usize, id, func.pending.clone())),
            }
        });
    }
    if completed {
        PROVISIONAL_COUNT[2].fetch_add(1, Ordering::Relaxed);
    }
    let _complete = CompleteAfter(up, id, provisional, completed);
    if beside {
        // a normal body for callers below O2, kept beside the full one -- not when this request's
        // builds depend on timing
        if !tainted {
            u.set_rir(id, func);
        }
        return;
    }
    u.set_rir(id, func);
    u.fns[id as usize].rir_from = from;
    if tainted {
        TAINT_BUILT.with(|b| b.borrow_mut().push((up as usize, id)));
    }
}

/// Lowering already produces legal RIR for both backends. Only oversized stack
/// aggregates require rewriting here: constructing them through temporary copies
/// can overflow application threads' stacks even before their code becomes hot.
pub(super) fn baseline_rir(options: &crate::options::Options, func: &mut relax_backend::rir::Func, ro: Option<relax_backend::passes::RoReader>) {
    if !func.slots.iter().any(|s| s.size >= BIG_SLOT) {
        return;
    }
    // Drop-flag branches and address copies obscure aggregate destinations. Simplify
    // only these exceptional bodies, without CSE, inlining, SROA or loop passes. (The passes
    // move SlotAddrs: the slots are no longer `born`.)
    for s in func.slots.iter_mut() {
        s.born = false;
    }
    relax_backend::passes::simplify(options, func, ro, true, false);
    for _ in 0..3 {
        let mut changed = relax_codegen::opt::forward_slot_dests(func);
        changed |= relax_codegen::opt::forward_slot_dests_x(options, func, BIG_SLOT);
        changed |= relax_codegen::opt::forward_slot_copies(func);
        if !changed { break; }
        relax_backend::passes::simplify(options, func, ro, true, false);
    }
    relax_codegen::opt::compact_slots(func);
}

/// Baseline codegen borrows the saved RIR directly. Normal O1 keeps its
/// addressing/layout rewrites separate from the immutable O3 input.
pub(super) fn tier0_codegen_rir<'a>(options: &crate::options::Options, rir: &'a relax_backend::rir::Func, fold: bool, rotate: bool) -> std::borrow::Cow<'a, relax_backend::rir::Func> {
    if rir.baseline { return std::borrow::Cow::Borrowed(rir); }
    let mut cg = rir.clone();
    // field promotion belongs to the code made from the RIR, not to the RIR callers inline: it
    // makes a function bigger, and the inliner reads sizes
    if fold && !relax_backend::stats::opt_off(options, "-promote") { relax_codegen::opt::promote_loop_memory(&mut cg); }
    if fold { relax_backend::passes::addr_modes(&mut cg); }
    if rotate && layout_for(options, &cg.name) { relax_backend::passes::rotate_loops(&mut cg); }
    std::borrow::Cow::Owned(cg)
}

pub(super) fn opt_pipeline(options: &crate::options::Options, func: &mut relax_backend::rir::Func, ro: Option<relax_backend::passes::RoReader>, cfg: &relax_codegen::opt::OptCfg, relayout: bool, full: bool, nounwind: &dyn Fn(u32) -> bool) {
    let _mem = crate::memstat::tag(crate::memstat::Tag::Opt);
    compile_watch(Some((&func.name, relax_codegen::opt::inst_count(func))));
    let mps = crate::memstat::peak_start();
    opt_pipeline_inner(options, func, ro, cfg, relayout, full, nounwind);
    crate::memstat::note_big("opt", &func.name, mps, || cg_shape(func));
    compile_watch(None);
}

pub(super) fn opt_pipeline_inner(options: &crate::options::Options, func: &mut relax_backend::rir::Func, ro: Option<relax_backend::passes::RoReader>, cfg: &relax_codegen::opt::OptCfg, relayout: bool, full: bool, nounwind: &dyn Fn(u32) -> bool) {
    crate::coverage::retire(func);
    verify_pass(func, "input (lowering / inlining)");
    // RELAX_DUMP_INPUT=<name suffix>: the RIR entering the optimiser
    if let Some(w) = dump_input() {
        if func.name.ends_with(w) {
            eprintln!("{}", func.dump());
        }
    }
    // calls of callees learnt not to unwind, and empty pads: plain calls
    relax_codegen::opt::demote_invokes(func, nounwind);
    if cfg.sroa {
        relax_codegen::opt::forward_const_slots(func, ro);
        verify_pass(func, "forward_const_slots");
    }
    if cfg.fold {
        // SROA on the lowered code first: one simplify (with CSE) then sees the scalars
        let t = relax_backend::stats::pass_clock();
        if full && cfg.sroa {
            relax_codegen::opt::forward_slot_copies(func);
            verify_pass(func, "forward_slot_copies");
            relax_codegen::opt::forward_slot_loads(func);
            verify_pass(func, "forward_slot_loads");
        }
        let s1 = cfg.sroa && relax_backend::passes::sroa(func);
        relax_backend::stats::pass_time(8, t);
        verify_pass(func, "sroa");
        if s1 {
            let t = relax_backend::stats::pass_clock();
            relax_backend::passes::live_dce(func);
            relax_backend::stats::pass_time(9, t);
            verify_pass(func, "live_dce");
        }
        relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        verify_pass(func, "simplify");
        // big values moved through temporaries (a struct literal with a large array, then
        // Box::new): build them in place, at every tier -- these frames overflow threads'
        // stacks, not only O3's
        // Rounds: a chain of whole copies (slot -> temp -> temp -> result buffer, as lowering
        // moves a struct literal through `Self { .. }`, a let and the return) collapses one
        // link per forwarding, and the drop-flag tests the moves left behind fold only once
        // the copies sit in one block (Score: SamplerBackend::new kept its 108 KB value in a
        // slot, copied into the result buffer, on the CoreAudio IO thread's 512 KB stack)
        // A wasm export's shipping body does this for every aggregate: each copy through a
        // temporary is code (a memory.copy) in the module, at any size
        let dests_min = if export_full() { EXPORT_DEST_SLOT } else { BIG_SLOT };
        for _ in 0..3 {
            if !(cfg.sroa && func.slots.iter().any(|s| s.size >= dests_min)) {
                break;
            }
            let mut ch = relax_codegen::opt::forward_slot_dests(func);
            verify_pass(func, "forward_slot_dests");
            ch |= relax_codegen::opt::forward_slot_dests_x(options, func, dests_min);
            verify_pass(func, "forward_slot_dests_x");
            if !full {
                ch |= relax_codegen::opt::forward_slot_copies(func);
                verify_pass(func, "forward_slot_copies");
            }
            if !ch {
                break;
            }
            relax_backend::passes::simplify(options, func, ro, cfg.imm, false);
            verify_pass(func, "simplify");
        }
        let t = relax_backend::stats::pass_clock();
        // copy prop has merged the slot address copies: chains the first pass could not
        // follow
        let mut fw = cfg.sroa && relax_codegen::opt::forward_const_slots(func, ro);
        verify_pass(func, "forward_const_slots");
        if full && cfg.sroa {
            fw |= relax_codegen::opt::forward_slot_copies(func);
            verify_pass(func, "forward_slot_copies");
            fw |= relax_codegen::opt::forward_slot_loads(func);
            verify_pass(func, "forward_slot_loads");
        }
        let s2 = full && cfg.sroa && relax_backend::passes::sroa(func);
        relax_backend::stats::pass_time(8, t);
        verify_pass(func, "sroa");
        if s2 {
            let t = relax_backend::stats::pass_clock();
            relax_backend::passes::live_dce(func);
            relax_backend::stats::pass_time(9, t);
            verify_pass(func, "live_dce");
        }
        if s2 || fw {
            relax_backend::passes::simplify(options, func, ro, cfg.imm, false);
            verify_pass(func, "simplify");
        }
        let t = relax_backend::stats::pass_clock();
        let l = cfg.licm && relax_backend::passes::licm(options, func);
        relax_backend::stats::pass_time(10, t);
        verify_pass(func, "licm");
        if l {
            relax_backend::passes::simplify(options, func, ro, cfg.imm, false);
            verify_pass(func, "simplify");
        }
    }
    let ts = relax_backend::stats::pass_clock();
    if cfg.fold {
        relax_backend::passes::sink_consts(func);
        verify_pass(func, "sink_consts");
    }
    relax_backend::stats::pass_time(6, ts);
    let ts = relax_backend::stats::pass_clock();
    if cfg.layout && relayout {
        relax_backend::passes::relayout(func);
        verify_pass(func, "relayout");
    }
    relax_backend::stats::pass_time(7, ts);
    // slots with disjoint lifetimes share stack where the backend lays out the frame
    // (relax_backend::frame::slot_layout, every tier)
    relax_codegen::opt::compact_slots(func);
}

/// slots from this size up make O1 forward big copies too
pub(super) const BIG_SLOT: u32 = 4096;

/// The smallest slot a wasm export's shipping O1 builds in its copy's destination
/// (forward_slot_dests_x): a whole copy of one is a `memory.copy` in the module
pub(super) const EXPORT_DEST_SLOT: u32 = 8;

/// RELAX_VERIFY_PASSES=1: verify the RIR after every pass (names the pass that broke it).
/// Fatal: a broken function panics with the pass's name (an ICE for the build: the body is
/// never compiled from broken RIR). The gates' diff_fast legs turn it on.
pub(super) fn verify_pass(func: &relax_backend::rir::Func, pass: &str) {
    compile_checkpoint();
    if let Err(e) = func.verify_after(pass) {
        panic!("relax: {}\n{}", e, func.dump());
    }
}

/// RELAX_TRACE=coro: one line per coroutine frame built (coro_frame), at its end: nesting depth,
/// the poll fn's name, inclusive and exclusive CPU ms (exclusive = less the frames built inside it).
pub(super) struct CoroTrace { pub(super) t0: u64, pub(super) child0: u64, pub(super) depth: usize, pub(super) name: String }

/// The blockers of a coroutine whose frame waits (Unit::coro_waiting).
pub(super) fn coro_deferred(u: &Unit, t: TyId) -> Option<Vec<TyId>> {
    u.coro_waiting.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(x, _)| *x == t).map(|(_, b)| b.clone())
}

pub(super) fn coro_undefer(u: &Unit, t: TyId) {
    u.coro_waiting.lock().unwrap_or_else(|e| e.into_inner()).retain(|(x, _)| *x != t);
}

/// lower.rs finish, for coroutine `ct` whose saved storage came from the layout so far of `deps`:
/// Err when that closes a cycle -- `ct` holds itself by value, directly or through coroutines whose
/// frames wait for it (rustc's layout_of cycle on a coroutine: E0733), with the cycle's members in
/// CORO_CYCLE for coro_frame; Ok: `ct` now waits for those frames.
pub(crate) fn coro_defer(u: &Unit, ct: TyId, deps: Vec<TyId>) -> Result<(), ()> {
    // the blockers, followed through the waiting coroutines, reaching `ct`
    let mut seen: Vec<TyId> = Vec::new();
    let mut stack = deps.clone();
    let mut closes = false;
    while let Some(t) = stack.pop() {
        if t == ct {
            closes = true;
        }
        if seen.contains(&t) {
            continue;
        }
        seen.push(t);
        if let Some(b) = coro_deferred(u, t) {
            stack.extend(b);
        }
    }
    if closes {
        // the waiting coroutines on a way back to `ct`, and `ct`
        let reaches = |from: TyId| {
            let (mut seen, mut stack) = (Vec::new(), vec![from]);
            while let Some(t) = stack.pop() {
                if t == ct {
                    return true;
                }
                if !seen.contains(&t) {
                    seen.push(t);
                    stack.extend(coro_deferred(u, t).unwrap_or_default());
                }
            }
            false
        };
        let mut members = vec![ct];
        members.extend(seen.into_iter().filter(|t| *t != ct && coro_deferred(u, *t).is_some() && reaches(*t)));
        CORO_CYCLE.with(|c| *c.borrow_mut() = members);
        return Err(());
    }
    let _k = crate::zone_alloc::kept();
    let mut w = u.coro_waiting.lock().unwrap_or_else(|e| e.into_inner());
    w.retain(|(x, _)| *x != ct);
    w.push((ct, deps.to_vec()));
    Ok(())
}

/// The layouts so far this thread served: sampled before and after a build, it says whether the
/// build may publish what it made.
pub(super) fn partial_layouts() -> u64 {
    PARTIAL_LAYOUTS.with(|c| c.get())
}

pub(super) fn partial_layout_served(u: &Unit) {
    PARTIAL_LAYOUTS.with(|c| c.set(c.get() + 1));
    // only coro_frame's lowering, on its own thread, has a busy coroutine: anything else that gets
    // here took another thread's
    if CORO_NEST.with(|c| c.get()) == 0 && coro_trace_on() {
        let at = BUILD_STACK.try_with(|s| s.borrow().last().copied()).ok().flatten();
        eprintln!("coro-trace\tlayout so far outside coro_frame\t{}", at.map_or("", |id| &*u.fns[id as usize].name));
    }
}

/// A coroutine's frame lowering (coro_frame), also when it unwinds (a cancelled request): it ends
/// with the coroutine no longer busy; the outermost one, unwinding, drops what a layout so far
/// built and sets the count back.
pub(super) struct CoroScope { pub(super) up: *mut Unit, pub(super) ct: TyId, pub(super) outermost: Option<u64> }

impl CoroScope {
    pub(super) fn enter(up: *mut Unit, ct: TyId) -> CoroScope {
        let depth = CORO_NEST.with(|c| c.replace(c.get() + 1));
        CoroScope { up, ct, outermost: (depth == 0).then(partial_layouts) }
    }
}

impl Drop for CoroScope {
    fn drop(&mut self) {
        let u = unsafe { &mut *self.up };
        u.coro_busy.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| *x != self.ct);
        CORO_NEST.with(|c| c.set(c.get() - 1));
        if let (Some(start), true) = (self.outermost, std::thread::panicking()) {
            u.coro_drop_partial();
            PARTIAL_LAYOUTS.with(|c| c.set(start));
        }
    }
}

impl CoroTrace {
    pub(super) fn enter(u: &Unit, id: u32) -> Option<CoroTrace> {
        if !coro_trace_on() { return None; }
        let (depth, child) = CORO_TRACE.with(|c| c.get());
        CORO_TRACE.with(|c| c.set((depth + 1, child)));
        let parent = match &u.fns[id as usize].key { FnKey::Closure(_, _, p) => u.fns[*p as usize].name.to_string(), _ => String::new() };
        Some(CoroTrace { t0: relax_session::clock::cpu_ns(), child0: child, depth, name: format!("{} in {}", u.fns[id as usize].name, parent) })
    }
}

impl Drop for CoroTrace {
    fn drop(&mut self) {
        let incl = relax_session::clock::cpu_ns() - self.t0;
        let (_, child) = CORO_TRACE.with(|c| c.get());
        let excl = incl.saturating_sub(child - self.child0);
        CORO_TRACE.with(|c| c.set((self.depth, self.child0 + incl)));
        eprintln!("coro-trace\t{}\t{:.1}\t{:.1}\t{:.0}\t{}", self.depth, incl as f64 / 1e6, excl as f64 / 1e6, crate::clock::ms_since_start(), self.name);
    }
}

// ------------------------------------------------------------ O3 (tier-up)
//
// Mechanism (runtime lane); the policy -- when a function is hot and how its O3 build
// is optimised -- is `Tier1Cfg` and `tier1_optimize` (backend lane).
//
// A function compiled lazily at O1 gets a cost budget: its table slot points at a
// count stub that takes the call's weight (call_weight: its code's size) from the budget and
// jumps to the O1 code; its loops take their back edges' cost from it too (rt_loop_hot). When
// the budget runs out the stub enters `rt_hot`, which decays the cost seen so far
// (tier_check); over the threshold it points the slot straight at the O1 code (no more
// counting) and queues the slot, under it the budget is refilled. A background thread builds the O3 code
// (compile_tier1) and stores it into the slot atomically: new calls run O3, frames
// already in O1 finish there (the old code stays mapped; `retired` keeps it findable
// for backtraces). The program never waits for O3: the O3 thread takes the unit lock
// only while nobody waits for it, gives it up between steps, and optimises + generates code
// from a snapshot without it.

/// Tier-up policy (backend lane). `None` in `Unit::tier1`: O1 only.
pub struct Tier1Cfg {
    /// the decayed cost (RELAX_O3_CALLS x O3_CALL_UNITS) at which a
    /// counted function is queued for O3
    pub threshold: u64,
    /// optimisation of the O3 build (inlining over every callee that has RIR by then)
    pub opt: relax_codegen::opt::OptCfg,
    /// callees that have no RIR yet are built for inlining up to this many source tokens
    pub src_toks: u32,
    /// RELAX_NOINL and RELAX_NOINL_CALLEE as O3 builds take them (noinl_env): the options', as at
    /// every tier. Set in code for a set scoped to the lower tiers (a test whose O1 code inlines
    /// nothing while its O3 code inlines as a session's does).
    pub noinl: Option<String>,
    pub noinl_callee: Option<String>,
}

impl Tier1Cfg {
    /// On by default; RELAX_O3=0 disables it. RELAX_O3_CALLS=n sets the hotness threshold
    /// (n x O3_CALL_UNITS: n calls of a ~160-byte fn).
    pub fn from_options(options: &crate::options::Options) -> Option<Tier1Cfg> {
        // on by default (RELAX_O3=0: O1 only, which then also inlines Relax core's small
        // functions itself). Hot = calls through the slot (count stub) or CPU samples (loops
        // in functions entered rarely: loop counters), as one decaying cost. Counter (hidden): first present 4.05-4.45 ->
        // 3.74-3.78 s, opt CPU 1.93 -> 1.6 s; bench_rt geomean 1.99 -> 2.05.
        if !options.tier1 {
            return None;
        }
        let threshold = tier_threshold(options.tier1_calls);
        let (noinl, noinl_callee) = noinl_env(options);
        Some(Tier1Cfg { threshold, opt: relax_codegen::opt::OptCfg::from_options(options), src_toks: TIER1_SRC_TOKS, noinl: noinl.clone(), noinl_callee: noinl_callee.clone() })
    }
}

/// How many calls deep the O3 nocapture oracle follows a parameter: at 4, `self.members.push(c)`
/// captured `self` and kept every `self.spectra` load in decode_spectra's loops (RELAX_OPT=-nocap8: 4).
pub(super) const NOCAP_DEPTH: u32 = 8;

// Only the root split may put a private part in this build's output.
pub(super) type OutlineRequest<'a> = Option<(OutlineBody, &'a mut Option<OutlinedPart>)>;

/// Explicit policy knobs for `tier1_optimize_body`, decoupling AOT bare-metal kernel builds
/// from JIT thread-local `EXPORT_O3` state and the process-global `PREP_SHARED` cache.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tier1Opts {
    /// Whole-program LTO (single-caller absorption, no cross-crate wall).
    pub lto: bool,
    /// Size-first cold sites (`minsize` at cold sites, used by wasm export).
    pub cold_tiny: bool,
    /// Read/write process-global `PREP_SHARED` memo (true for live JIT, FALSE for auxiliary AOT units!).
    pub shared_prep: bool,
}

impl Tier1Opts {
    pub(crate) fn jit() -> Self {
        let exp = export_o3_mode();
        Self {
            lto: exp && crate::wasm_export::o3_lto(),
            cold_tiny: exp && crate::wasm_export::o3_cold_tiny(),
            shared_prep: true,
        }
    }

    pub(crate) fn aot_kernel() -> Self {
        Self { lto: true, cold_tiny: false, shared_prep: false }
    }
}

/// Bare-metal AOT kernel callee attributes: full O3 (`inline_all = true`, `core_hint = true`,
/// `into_unverified = false`) plus `ATTR_COLD` on `#[cold]` / diverging / panic / fmt callees
/// so whole-kernel LTO single-caller absorption never pulls cold error paths into hot callers.
pub(crate) fn aot_kernel_callee_attrs(u: &Unit, c: u32) -> Result<u8, &'static str> {
    let mut attrs = callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, c, true, true, false)?;
    // `callee_attrs(..., core_hint = true)` adds implicit `ATTR_HINT` to every user function
    // (designed for JIT O3 where only a few hot roots tier up and unvisited callees get `ATTR_COLD`).
    // In whole-kernel AOT (all functions compiled at O3 without PGO `ATTR_COLD`), match rustc/LLVM:
    // keep implicit `ATTR_HINT` on `core`/`alloc`/closures/shims/glue, while user/driver functions
    // keep their actual source `#[inline]` / `#[inline(always)]` attributes (and small unannotated
    // helpers still inline via `RULE_COST`, `RULE_TINY`, `RULE_SMALL_LEAF`, and `RULE_SINGLE`).
    if let FnKey::Inst(d, _) = &u.fns[c as usize].key {
        let krate = u.prog.def(*d).krate;
        let kname = u.prog.syms.str(u.prog.crates[krate as usize].name);
        if krate != u.core_crate && kname != "alloc" {
            let src_attrs = inline_attrs(&u.prog, *d);
            if src_attrs & relax_codegen::opt::ATTR_HINT == 0 {
                attrs &= !relax_codegen::opt::ATTR_HINT;
            }
        }
    }
    if is_cold_fn(u, c) {
        attrs |= relax_codegen::opt::ATTR_COLD;
    }
    Ok(attrs)
}

/// Whole-kernel interprocedural summaries solved once over the lowered kernel call graph
/// in deterministic `BTreeMap` order (pure Tarjan SCC fixpoint, zero host unit mutation).
pub(crate) fn aot_kernel_ip_summaries(
    u: &Unit,
    lowered: &std::collections::BTreeMap<u32, std::sync::Arc<relax_backend::rir::Func>>,
) -> crate::fxhash::HashMap<u32, relax_backend::rir::IpSummary> {
    let mut nodes = Vec::with_capacity(lowered.len());
    for (&id, f) in lowered {
        let mut callees = Vec::new();
        ip_callees(f, &mut callees);
        callees.sort_unstable();
        callees.dedup();
        nodes.push((id, f.clone(), callees));
    }
    let take = IpTake {
        nodes,
        known: Default::default(),
        missing: Vec::new(),
        generation: 0,
    };
    let solved = ip_summary_solve(&u.rs, &take);
    let mut out = crate::fxhash::HashMap::default();
    for (id, sum, _) in solved {
        if sum.has_facts() {
            out.insert(id, sum);
        }
    }
    out
}

/// Deterministic structural block frequencies for bare-metal AOT kernel inlining and emission.
pub(crate) fn aot_kernel_structural_freqs(f: &relax_backend::rir::Func) -> Vec<f32> {
    inline_structural_freqs(f)
}

/// Runs the full `tier1_optimize_body` O3 pipeline on one bare-metal AOT kernel function
/// using `Tier1Opts::aot_kernel()` (`lto = true`, `cold_tiny = false`, `shared_prep = false`),
/// deterministic `inline_structural_freqs`, and zero host JIT global cache pollution.
pub(crate) fn aot_kernel_optimize_body(
    options: &crate::options::Options,
    func: &mut relax_backend::rir::Func,
    id: u32,
    name: &str,
    snap: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)],
    get: &dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)>,
    single: &dyn Fn(u32, u32) -> bool,
    ro: Option<relax_backend::passes::RoReader>,
    cfg: &relax_codegen::opt::OptCfg,
    nounwind: &dyn Fn(u32) -> bool,
    hot: bool,
) -> Vec<(u32, usize)> {
    static AOT_INLINE_STATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let mut frequencies = |_round: usize, f: &relax_backend::rir::Func| {
        (!options.no_block_freq).then(|| inline_structural_freqs(f))
    };
    let mut rule_tally = [0u32; relax_codegen::opt::RULE_NAMES.len()];
    tier1_optimize_body_with(
        options,
        func,
        id,
        name,
        snap,
        get,
        single,
        ro,
        cfg,
        nounwind,
        &mut frequencies,
        hot,
        None,
        &mut rule_tally,
        &AOT_INLINE_STATS,
        Tier1Opts::aot_kernel(),
        None,
    )
}

/// Runs `tier1_optimize_body` demand-driven across a bare-metal kernel, sharing one
/// unit-local `InlineBodies` (with `shared_prep = false`) so every callee in the kernel
/// call graph is prepared bottom-up at most once with zero global `PREP_SHARED` pollution.
/// `next_item` supplies the next live `(id, name, func, hot)` to optimize and receives the
/// optimized `Func` back via `on_done` (allowing deterministic demand-driven reachability
/// so helpers that are 100%-inlined away never waste O3 optimization time).
pub(crate) fn aot_kernel_optimize_demand(
    options: &crate::options::Options,
    snap: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)],
    get: &dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)>,
    single: &dyn Fn(u32, u32, u32) -> bool,
    ro: Option<relax_backend::passes::RoReader>,
    cfg: &relax_codegen::opt::OptCfg,
    nounwind: &dyn Fn(u32) -> bool,
    mut next_item: impl FnMut() -> Option<(u32, String, relax_backend::rir::Func, bool)>,
    mut on_done: impl FnMut(u32, relax_backend::rir::Func),
) {
    static AOT_INLINE_STATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let t1 = Tier1Opts::aot_kernel();
    let reads: std::cell::RefCell<Vec<PrepReads>> = std::cell::RefCell::new(Vec::new());
    let prep_single = |_o: u32, _c: u32| false;
    let bodies = InlineBodies::new(options, u32::MAX, snap, get, &reads, &prep_single, ro, cfg, nounwind).with_opts(t1);
    let mut rule_tally = [0u32; relax_codegen::opt::RULE_NAMES.len()];
    while let Some((id, name, mut func, hot)) = next_item() {
        if !func.naked {
            let mut frequencies = |_round: usize, f: &relax_backend::rir::Func| {
                (!options.no_block_freq).then(|| inline_structural_freqs(f))
            };
            let caller_single = |owner: u32, c: u32| single(id, owner, c);
            let _ = tier1_optimize_body_with(
                options,
                &mut func,
                id,
                &name,
                snap,
                get,
                &caller_single,
                ro,
                cfg,
                nounwind,
                &mut frequencies,
                hot,
                None,
                &mut rule_tally,
                &AOT_INLINE_STATS,
                t1,
                Some(&bodies),
            );
        }
        on_done(id, func);
    }
}

/// The body of `tier1_optimize` (jit.rs).
pub(super) fn tier1_optimize_body(options: &crate::options::Options, func: &mut relax_backend::rir::Func, id: u32, name: &str, snap: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)], get: &dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)>, single: &dyn Fn(u32, u32) -> bool, ro: Option<relax_backend::passes::RoReader>, cfg: &relax_codegen::opt::OptCfg, nounwind: &dyn Fn(u32) -> bool, frequencies: &mut dyn FnMut(usize, &relax_backend::rir::Func) -> Option<Vec<f32>>, hot: bool, outline: OutlineRequest<'_>, rule_tally: &mut [u32; relax_codegen::opt::RULE_NAMES.len()], inline_stats_on: &'static std::sync::OnceLock<bool>) -> Vec<(u32, usize)> {
    tier1_optimize_body_with(options, func, id, name, snap, get, single, ro, cfg, nounwind, frequencies, hot, outline, rule_tally, inline_stats_on, Tier1Opts::jit(), None)
}

fn tier1_optimize_body_with(options: &crate::options::Options, func: &mut relax_backend::rir::Func, id: u32, name: &str, snap: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)], get: &dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)>, single: &dyn Fn(u32, u32) -> bool, ro: Option<relax_backend::passes::RoReader>, cfg: &relax_codegen::opt::OptCfg, nounwind: &dyn Fn(u32) -> bool, frequencies: &mut dyn FnMut(usize, &relax_backend::rir::Func) -> Option<Vec<f32>>, hot: bool, outline: OutlineRequest<'_>, rule_tally: &mut [u32; relax_codegen::opt::RULE_NAMES.len()], inline_stats_on: &'static std::sync::OnceLock<bool>, t1: Tier1Opts, shared_bodies: Option<&InlineBodies<'_>>) -> Vec<(u32, usize)> {
    let _cost_opt = relax_codegen::fncost::phase(4);
    relax_codegen::fncost::size(true, func);
    func.baseline = false;
    // sroa may keep a slot in registers across a call that provably keeps no pointer to it
    // (the callee's RIR in the snapshot; its own calls one level down); removed below
    struct NocapGuard;
    impl Drop for NocapGuard {
        fn drop(&mut self) {
            relax_backend::passes::set_sroa_nocapture(None);
        }
    }
    // what a bottom-up preparation reads (InlineBodies::prepare): recorded while one runs
    let reads: std::cell::RefCell<Vec<PrepReads>> = std::cell::RefCell::new(Vec::new());
    let _guard = NocapGuard;
    {
        // SAFETY: the oracle borrows `get` and `reads` only while this function runs: the guard removes it
        // before `get` goes out of scope, also when the optimiser panics
        let get_static: &'static dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)> = unsafe { std::mem::transmute(get) };
        // callees' params, depth-limited (NOCAP_DEPTH: a Vec's push -> grow_one -> grow_amortized ->
        // finish_grow -> allocator chain is 5 calls deep);
        // false for a query already in progress (recursion). Memoised per (callee, param, depth)
        // only when no answer below came from an in-progress query, so every answer is the one a
        // fresh query gives, whatever was asked before; each answer keeps the slots it read, which
        // a bottom-up preparation's read set takes in (PrepShared). Returns (answer, depended on an
        // in-progress query); `out` gets the slots read.
        type NocapMemo = std::cell::RefCell<crate::fxhash::HashMap<(u32, usize, u32), Option<(bool, Vec<u32>)>>>;
        fn nocap(get: &dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)>, memo: &NocapMemo, cid: u32, k: usize, depth: u32, out: &mut Vec<u32>) -> (bool, bool) {
            if depth == 0 {
                return (false, false);
            }
            match memo.borrow().get(&(cid, k, depth)) {
                Some(Some((r, reads))) => { out.extend_from_slice(reads); return (*r, false); }
                Some(None) => return (false, true),
                None => {}
            }
            let mut reads = vec![cid];
            let Some((fp, _)) = get(cid) else { out.push(cid); return (false, false) };
            memo.borrow_mut().insert((cid, k, depth), None);
            let f2 = unsafe { &*fp };
            let tainted = std::cell::Cell::new(false);
            let sub_reads = std::cell::RefCell::new(Vec::new());
            let sub = |c2: &relax_backend::rir::Callee, k2: usize| -> bool {
                match c2 {
                    relax_backend::rir::Callee::Fn(i2) => {
                        let (r, t) = nocap(get, memo, *i2, k2, depth - 1, &mut sub_reads.borrow_mut());
                        if t { tainted.set(true); }
                        r
                    }
                    _ => false,
                }
            };
            let r = relax_codegen::opt::param_nocapture(f2, k, &sub);
            reads.extend(sub_reads.into_inner());
            reads.sort_unstable();
            reads.dedup();
            out.extend_from_slice(&reads);
            if tainted.get() {
                memo.borrow_mut().remove(&(cid, k, depth));
            } else {
                memo.borrow_mut().insert((cid, k, depth), Some((r, reads)));
            }
            (r, tainted.get())
        }
        let memo: NocapMemo = Default::default();
        let reads_static: &'static std::cell::RefCell<Vec<PrepReads>> = unsafe { std::mem::transmute(&reads) };
        relax_backend::passes::set_sroa_nocapture(Some(Box::new(move |c: &relax_backend::rir::Callee, k: usize| -> bool {
            let relax_backend::rir::Callee::Fn(cid) = c else { return false };
            let mut rd = Vec::new();
            let r = nocap(get_static, &memo, *cid, k, if relax_backend::stats::opt_env_off("-nocap8") { 4 } else { NOCAP_DEPTH }, &mut rd).0;
            if let Some(rec) = reads_static.borrow_mut().last_mut() { rec.bodies.extend(rd); }
            r
        })));
    }
    // RELAX_INLINE_STATS=1: per O3 build; =prep: also per bottom-up preparation
    // the census (env) or only the optimisation remarks (always: makepad inspect `asm`, `remarks`)
    let census = *inline_stats_on.get_or_init(|| std::env::var("RELAX_INLINE_STATS").map_or(false, |v| v == "1" || v == "prep"));
    let mut inline_stats = if census { relax_codegen::opt::InlineStats::default() } else { relax_codegen::opt::InlineStats::remarks() };
    // Bottom-up, as LLVM's CGSCC inliner: every callee in the snapshot is simplified first, its
    // own inlining included; a site takes that body when its optimised form passes the rules and
    // fits, else the snapshot body (top-down). A pure function of the snapshot, so replay stays
    // exact.
    let get_rec = |c: u32| {
        if let Some(r) = reads.borrow_mut().last_mut() { r.bodies.push(c); }
        get(c)
    };
    // PGO: a counted root prepares the cross-crate callees its hot sites may take (XCratePolicy)
    let caller_has_pgo = relax_backend::profile::has_counts(func);
    let local_bodies = shared_bodies.is_none().then(|| {
        InlineBodies::new(options, id, snap, &get_rec, &reads, single, ro, cfg, nounwind)
            .with_caller_pgo(caller_has_pgo)
            .with_opts(t1)
    });
    let bodies = shared_bodies.unwrap_or_else(|| local_bodies.as_ref().unwrap());
    let prep_ns = std::cell::Cell::new(0u64);
    let prepared = |c: u32| {
        if !cfg.inline || (shared_bodies.is_some() && bodies.in_same_scc(id, c)) {
            return None;
        }
        let tp = cpu_ns();
        let r = bodies.prepared(c);
        prep_ns.set(prep_ns.get() + cpu_ns() - tp);
        r
    };
    compile_checkpoint();
    let mut inlined = tier1_simplify(options, func, id, name, get, &prepared, single, ro, cfg, nounwind, frequencies, Some(&mut inline_stats), None, None, hot, outline, t1);
    *rule_tally = inline_stats.rules.map(|n| n as u32);
    if t1.shared_prep {
        crate::inspect::remarks::record_inline(id, std::mem::take(&mut inline_stats.remarks));
    }
    compile_checkpoint();
    bodies.expand(&mut inlined, None);
    if t1.shared_prep {
        TIER1_PREP[0].fetch_add(prep_ns.get(), Ordering::Relaxed);
        TIER1_PREP[2].fetch_add(bodies.index.borrow().values().filter(|b| b.is_some()).count() as u64, Ordering::Relaxed);
    }
    use relax_backend::passes::FuncFeatureMask as Mask;
    let mut mask = Mask::scan(func);
    // array iterators (a slot read at runtime offsets): their scalar fields in registers, so
    // the iteration counter can drive full unrolling below
    if cfg.fold && cfg.sroa && mask.allows(func, Mask::HAS_SLOTS) && relax_codegen::opt::promote_dyn_read_slots(func) {
        // the cells' entry zeros that a write always precedes are dead by liveness only
        relax_backend::passes::live_dce(func);
        relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        mask = Mask::scan(func);
    }
    // Discharge redundant bounds edges before the unroller classifies early exits.
    if cfg.fold && relax_codegen::ranges::fold_ranges(options, func) {
        relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        mask = Mask::scan(func);
    }
    // loops with a small constant trip count: fully unrolled (each copy's counter a constant);
    // a second round reaches the loop around an unrolled inner one
    let mut unrolled = false;
    for _ in 0..2 {
        compile_checkpoint();
        if !(cfg.fold && mask.allows(func, Mask::HAS_LOOP) && relax_codegen::loops::unroll_const_loops(options, func)) {
            break;
        }
        unrolled = true;
        relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        // the original loops the copies replaced: unreachable now, emptied for the passes below
        relax_codegen::loops::clear_unreachable(func);
        // an unrolled byte fill (`[0u8; 8]`) is word stores: one cell for sroa below
        mask = Mask::scan(func);
        if mask.allows(func, Mask::HAS_BYTE_STORE) { relax_codegen::loops::merge_stores(options, func); }
        // unrolled reads at constant offsets: the slots they read can now go to registers (a
        // write-through counter's stores nobody reads go first, then the copy chains)
        if cfg.sroa && mask.allows(func, Mask::HAS_SLOTS) && relax_codegen::opt::dead_slot_stores(func) {
            relax_codegen::opt::forward_slot_copies(func);
        }
        // a store and its load that the unrolled loop sat between are one block now: forward
        // (`data[i..i + 8].try_into().unwrap_or([0; 8])`: the Result's tag stored, the default's
        // fill loop, the tag loaded -- the always-Ok branch and the payload's slot chain stayed)
        if cfg.sroa && mask.allows(func, Mask::HAS_SLOTS) && relax_codegen::opt::forward_slot_loads(func) {
            relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
            relax_codegen::opt::dead_slot_stores(func);
        }
        if cfg.sroa && relax_backend::passes::sroa(func) {
            relax_backend::passes::live_dce(func);
            relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        }
        mask = Mask::scan(func);
    }
    // Unrolled copies read a loop's array at constant offsets: once those loads are forwarded
    // its stores of borrows die, and the slots they borrowed no longer escape -- the copies of
    // those slots can join now (reconcile's `[(&mut entry.a, ..), (..)]`: the entry's moves
    // through the match tuple; GAPB)
    if unrolled && cfg.sroa && !relax_backend::stats::opt_off(options, "-postinline") && !relax_backend::stats::opt_off(options, "-unrollclean") {
        relax_codegen::loops::clear_unreachable(func);
        relax_backend::passes::live_dce(func);
        if mask.allows(func, Mask::HAS_SLOTS) { slot_cleanup(options, func, ro, cfg); }
        mask = Mask::scan(func);
    }
    // a live session's guards: the constant loops of the copies are gone (and the calls the
    // passes removed), so more of them share one copy version read
    relax_codegen::opt::share_copy_ver_reads(options, func);
    // a copy of a stepped pointer's previous value (partition's gap, insertion's hole) read as
    // the pointer minus its step: accesses through both share one base (load forwarding)
    if cfg.fold && mask.allows(func, Mask::HAS_LOOP) && relax_codegen::version::prev_iv_copies(options, func) {
        verify_pass(func, "prev_iv_copies");
        relax_backend::passes::simplify_fold_dce(func, ro, cfg.imm);
        mask = Mask::scan(func);
    }
    // iterator steps: the element pointer's accesses read the advanced cursor, one register
    if cfg.fold {
        relax_codegen::opt::fold_post_increments(func);
    }
    // Rust min/max whose second operand is never NaN: one minss/maxss (bounding boxes)
    if cfg.fold && mask.allows(func, Mask::HAS_FLOAT) {
        relax_codegen::opt::min_max_non_nan(options, func);
    }
    // compares a small set of possible operand values decides (tuple `lt` through Ordering)
    if cfg.fold && !relax_backend::stats::opt_off(options, "-smallsets") && relax_codegen::opt::fold_small_sets(func) {
        relax_backend::passes::simplify_fold_dce(func, ro, cfg.imm);
        mask = Mask::scan(func);
    }
    // bounds checks the counted loop's range implies once a guard in front of it holds: a
    // check-free clone (rotation, unrolling, vectorisation take it), the original as fallback
    if cfg.fold && mask.allows(func, Mask::HAS_LOOP) && relax_codegen::version::version_bounds_loops(options, func) {
        verify_pass(func, "version_bounds_loops");
        relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        mask = Mask::scan(func);
    }
    // a branch on a loop-invariant condition: one small loop per outcome, chosen once in front
    if cfg.fold && mask.allows(func, Mask::HAS_LOOP) && relax_codegen::version::unswitch_loops(options, func) {
        verify_pass(func, "unswitch_loops");
        relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        mask = Mask::scan(func);
    }
    // Run after both inlining rounds and before small slots share storage:
    // aggregate ABI halves and partial byte buffers still name distinct slots.
    if cfg.fold && cfg.sroa && !options.no_vectorize && mask.allows(func, Mask::HAS_SLOTS | Mask::HAS_VEC) && relax_codegen::opt::promote_vector_slots(func) {
        verify_pass(func, "promote_vector_slots");
        relax_backend::passes::live_dce(func);
        relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        if relax_backend::passes::sroa(func) {
            relax_backend::passes::live_dce(func);
            relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        }
        verify_pass(func, "vector slot cleanup");
        mask = Mask::scan(func);
    }
    // values built in a temporary and copied into place: stored there directly (the
    // temporary's stores die below)
    if cfg.fold && cfg.sroa && mask.allows(func, Mask::HAS_SLOTS) && relax_codegen::opt::stores_for_copies(func) {
        verify_pass(func, "stores_for_copies");
    }
    if !func.slots.is_empty() { relax_codegen::opt::compact_slots(func); }
    // stores into slot bytes nobody reads back: the forwarding passes above left them behind
    // (a `[0u8; 8]` buffer filled by copy_from_slice and read by from_le_bytes, the load
    // forwarded from the source: zero-fill and copy stores, every refill)
    if cfg.sroa && mask.allows(func, Mask::HAS_SLOTS) && relax_codegen::opt::dead_slot_stores(func) {
        relax_backend::passes::live_dce(func);
    }
    // loops storing zeros over every element of an array (`[T::default(); N]`): one memset
    if cfg.fold && mask.allows(func, Mask::HAS_LOOP) && relax_codegen::loops::zero_fill_loops(options, func) {
        relax_codegen::loops::clear_unreachable(func);
        relax_backend::passes::live_dce(func);
        verify_pass(func, "zero_fill_loops");
        mask = Mask::scan(func);
    }
    if cfg.licm && !relax_backend::stats::opt_off(options, "-promote") && mask.allows(func, Mask::HAS_LOOP) && relax_codegen::opt::promote_loop_memory(func) {
        verify_pass(func, "promote_loop_memory");
        mask = Mask::scan(func);
    }
    if cfg.layout && layout_for(options, name) {
        // branches on `x & y` / `x | y` of compares (version guards): two compare-and-branches
        if relax_backend::passes::split_branch_conditions(options, func) {
            verify_pass(func, "split_branch_conditions");
            mask = Mask::scan(func);
        }
        if mask.allows(func, Mask::HAS_LOOP) { relax_backend::passes::rotate_loops(func); }
        // a rotated slice loop's entry test compares indices, its pointers built on entry only
        if cfg.fold && relax_codegen::opt::fold_empty_tests(options, func) {
            verify_pass(func, "fold_empty_tests");
        }
    }
    // hot code: small counted single-block loops unrolled (rotation made them single blocks;
    // address modes then fold the copies' i + j into displacements)
    // integer sum reductions over arrays: vector loops in front of the scalar ones (before
    // unrolling, which then takes the scalar remainder loops as before)
    if relax_codegen::loops::vectorize_reductions(options, func) {
        mask = Mask::scan(func);
    }
    if mask.allows(func, Mask::HAS_LOOP) && relax_codegen::loops::unroll_loops(options, func) {
        mask = Mask::scan(func);
    }
    // byte stores of one value's bytes -> one wide store (before address modes)
    if mask.allows(func, Mask::HAS_BYTE_STORE) { relax_codegen::loops::merge_stores(options, func); }
    // contiguous narrow loads assembled via shifts/ORs -> one wide load (before address modes)
    if mask.allows(func, Mask::HAS_NARROW_LOAD) { relax_codegen::loops::merge_loads(options, func); }
    // f32 lane stores of one 16 bytes -> one vector store
    if !options.no_vectorize && mask.allows(func, Mask::HAS_FLOAT) { relax_codegen::loops::merge_lane_stores(options, func); }
    if cfg.fold {
        // steps of an unrolled copy hang off the first value (offsets fold into address modes)
        if relax_codegen::loops::flatten_step_chains(func) {
            relax_backend::passes::live_dce(func);
        }
        relax_backend::passes::addr_modes(func);
        if relax_codegen::opt::fold_scaled_offsets(func) {
            relax_backend::passes::dce(func);
        }
        if mask.allows(func, Mask::HAS_SLOTS) && relax_codegen::loops::dead_slot_init(options, func) {
            relax_backend::passes::live_dce(func);
            verify_pass(func, "dead_slot_init");
        }
        // results computed early for one later use move next to it (O3)
        relax_codegen::opt::sink_single_uses(func);
        // loads only one successor's region reads move into it (the scan loop's per-element
        // field load, read only when the element matches)
        if !relax_backend::stats::opt_off(options, "-sinkload") {
            relax_codegen::opt::sink_loads_to_successor(func);
        }
        // masks and casts whose results are read only within the kept bits: copies, read
        // through within their blocks (the allocator joins a copy only with a value in no unit)
        if relax_codegen::opt::drop_undemanded_masks(options, func) {
            relax_backend::passes::local_copy_prop(func);
            relax_backend::passes::dce(func);
        }
        // accesses through a constant offset of a base that is still live read the base
        if relax_codegen::opt::fold_offset_bases(options, func) {
            relax_backend::passes::dce(func);
        }
        // reads of a temporary a variable was copied from read the variable: one register
        relax_codegen::opt::reuse_copied_variables(options, func);
        // bit readers' `x & ((1 << n) - 1)`: one bzhi (x64 BMI2) / bic of a shifted -1 (arm64)
        if relax_codegen::opt::form_bzhi(options, func) {
            relax_backend::passes::dce(func);
        }
        // copies the late folds left unread (an unrolled pointer's per-copy values once address
        // modes read the base: `lea rcx,[rdi+1]; mov r8,rcx` before r8 is loaded over)
        if !relax_backend::stats::opt_off(options, "-latedce") {
            relax_backend::passes::live_dce(func);
        }
    }
    // a state machine's self-looping arms jump straight back to themselves through a copy of
    // the loop's latch and header, past the dispatch (last: every loop pass has run, and the
    // switch lowering of the back end sees the dispatch left for the other edges);
    // RELAX_OPT=-selfstate off
    if cfg.fold && cfg.layout && layout_for(options, name) && relax_backend::passes::self_state_on(options) && mask.allows(func, Mask::HAS_LOOP) && relax_backend::passes::specialize_state_self_loops(func) {
        verify_pass(func, "specialize_state_self_loops");
        // the copies' dispatch compare and other values only the skipped tests read
        relax_backend::passes::live_dce(func);
    }
    if census { inline_stats.report(name); }
    inlined
}

/// The snapshot callees as a caller's O3 build inlines them: bottom-up over the snapshot's call
/// graph (strongly connected components, callees first, as LLVM's CGSCC inliner), each callee
/// gets `tier1_simplify` against its callees' prepared bodies, so a caller inlines the callee with
/// that callee's own inlining (apply_layout_table keeps pair_pos::apply when a closure inlines
/// it), and its rules and costs see the callee's optimised body. What moves is the body after the
/// callee's first inlining round, unoptimised: the caller's pipeline then runs once over it, as it
/// does over snapshot bodies (inlining the optimised body, png_decode lost its vectorised row
/// filter: the second simplify left a rotated loop that fold_post_increments and the stream
/// vectoriser do not match; 1.79x). Members of one component see each other's snapshot bodies.
/// Everything here is a function of the snapshot alone (frequencies are structural), so replay
/// stays exact, and the O3 builds of one run share a callee's preparation while its inputs are
/// the same (`PREP_SHARED`).
pub(super) struct InlineBodies<'a> {
    pub(super) options: &'a crate::options::Options,
    pub(super) root: u32,
    pub(super) get: &'a dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)>,
    pub(super) reads: &'a std::cell::RefCell<Vec<PrepReads>>,
    pub(super) single: &'a dyn Fn(u32, u32) -> bool,
    pub(super) ro: Option<relax_backend::passes::RoReader>,
    pub(super) cfg: &'a relax_codegen::opt::OptCfg,
    pub(super) nounwind: &'a dyn Fn(u32) -> bool,
    /// snapshot slot -> (its component in the call graph outside cold blocks, it calls a snapshot body)
    pub(super) node: crate::fxhash::HashMap<u32, (usize, bool)>,
    /// the snapshot's body and attributes per slot, read without recording (the comparisons of
    /// shared preparations)
    pub(super) snap_of: crate::fxhash::HashMap<u32, (&'a std::sync::Arc<relax_backend::rir::Func>, u8)>,
    /// the preparations made or taken so far (None: none for that slot)
    pub(super) index: std::cell::RefCell<crate::fxhash::HashMap<u32, Option<std::sync::Arc<Prepared>>>>,
    /// the root has PGO counts: a cross-crate callee is prepared up to what `XCratePolicy` takes
    pub(super) caller_has_pgo: bool,
    /// policy knobs (LTO, cold_tiny, whether to read/write global `PREP_SHARED`)
    pub(super) t1: Tier1Opts,
}

/// One callee prepared bottom-up.
pub(super) struct Prepared {
    /// the first inlining round's output, unoptimised: what a site inlines
    pub(super) raw: relax_backend::rir::Func,
    /// the optimised body: what prices the site
    pub(super) priced: relax_backend::rir::Func,
    /// every slot whose body `raw` took, transitively
    pub(super) deps: Vec<u32>,
    /// the content stamp of the three: what a caller's preparation read
    pub(super) stamp: u128,
}

impl Prepared {
    pub(super) fn new(raw: relax_backend::rir::Func, priced: relax_backend::rir::Func, deps: Vec<u32>) -> Prepared {
        use std::hash::Hash;
        let mut h = relax_session::sip::Sip128::new();
        (body_stamp(&raw), body_stamp(&priced), &deps).hash(&mut h);
        let stamp = h.finish128().max(1);
        Prepared { raw, priced, deps, stamp }
    }
}

/// What one bottom-up preparation read: snapshot bodies (and absent slots) by slot, through the
/// inliner, its chain and size queries, nounwind and the nocapture oracle; other callees'
/// preparations (by their content stamps); single-caller facts.
#[derive(Default)]
pub(super) struct PrepReads {
    pub(super) bodies: Vec<u32>,
    pub(super) prepared: Vec<(u32, u128)>,
    pub(super) singles: Vec<(u32, u32, bool)>,
}

/// A callee's preparation, kept for the next O3 build of this run whose snapshot gives the same
/// answers to everything it read (LLVM processes a callee once, bottom-up over the whole program;
/// O3 builds see per-caller snapshots, so a callee's preparation is shared when its reads agree).
/// Bodies and preparations are named by what they contain (`body_stamp`, `Prepared::stamp`),
/// never by address: each build puts its counts on copies of the bodies, and a preparation made
/// again equal to the one before keeps its callers' entries good.
pub(super) struct PrepShared {
    pub(super) env: PrepEnv,
    /// (slot, body stamp or 0 when absent, attributes)
    pub(super) bodies: Vec<(u32, u128, u8)>,
    /// (slot, its preparation's stamp or 0 when it had none)
    pub(super) prepared: Vec<(u32, u128)>,
    pub(super) singles: Vec<(u32, u32, bool)>,
    /// None: its first round inlined nothing (its callers take the snapshot body)
    pub(super) body: Option<std::sync::Arc<Prepared>>,
    /// the nounwind answers the preparation consulted: asked again when the entry is compared, so
    /// the build's recorded nounwind inputs are the ones a fresh preparation records
    pub(super) nounwind: Vec<(u32, bool)>,
    /// approximate resident bytes held by this entry (metadata + unique `Prepared` raw/priced RIRs)
    pub(super) bytes: u64,
    /// monotonic access epoch (bumped on insert and cache hit for byte-bounded LRU eviction)
    pub(super) touched: AtomicU64,
}

/// What a preparation reads beside its bodies: the live-patch epoch (a patch can change read-only
/// data a body folds), the read-only data reader (its function and its unit), and the size a
/// counted root's `XCratePolicy` lets a cross-crate callee's preparation grow to (0: the root
/// has no counts, the policy is off, or this is a same-crate callee).
pub(super) type PrepEnv = (u64, usize, usize, usize);

/// The first clause of a shared preparation this build's snapshot answers differently
/// (`TIER1_PREP[PREP_WHY..]`, in the order run.rs prints them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrepMiss {
    /// a body's content, a nounwind answer, or the environment
    Body,
    Attrs,
    /// a body there now and not then, or the other way round
    Presence,
    Preparation,
    Single,
}

pub(super) const PREP_WHY: usize = 5;

/// A body's content stamp: everything a caller's inliner can read of it or copy from it (its
/// structure with block counts and positions, its name, guards and digests). Never 0 (an absent
/// body's).
pub(super) fn body_stamp(f: &relax_backend::rir::Func) -> u128 {
    use std::hash::Hash;
    let mut h = relax_session::sip::Sip128::new();
    f.hash_body_mapped(&mut h, &mut |s| s);
    (&f.name, &f.patch_flag, &f.unguarded_flags, &f.copy_ver, &f.guard_size, &f.param_ints, &f.inl_waits).hash(&mut h);
    for d in std::iter::once(&f.digest).chain(&f.inl_digest) {
        d.as_ref().map(|d| (d.raw, &d.slots, &d.syms)).hash(&mut h);
    }
    h.finish128().max(1)
}

pub(super) type StampMemo = HashMap<u32, [Option<(std::sync::Weak<relax_backend::rir::Func>, u128)>; 2]>;

/// `body_stamp` of slot `slot`'s body `a`, hashed once per body.
pub(super) fn stamp_of(slot: u32, a: &std::sync::Arc<relax_backend::rir::Func>) -> u128 {
    let at = std::sync::Arc::as_ptr(a);
    if let Some(e) = BODY_STAMPS.lock().unwrap_or_else(|e| e.into_inner()).get(&slot) {
        if let Some((_, s)) = e.iter().flatten().find(|x| x.0.as_ptr() == at) {
            return *s;
        }
    }
    let s = body_stamp(a);
    crate::zone_alloc::kept_with(|| {
        let mut m = BODY_STAMPS.lock().unwrap_or_else(|e| e.into_inner());
        let e = m.entry(slot).or_default();
        e[1] = e[0].take();
        e[0] = Some((std::sync::Arc::downgrade(a), s));
    });
    s
}

pub(super) struct CountedEntry {
    pub(super) base: std::sync::Weak<relax_backend::rir::Func>,
    pub(super) copy: std::sync::Arc<relax_backend::rir::Func>,
    pub(super) bytes: u64,
    pub(super) touched: u64,
}

pub(super) type CountedCopies = HashMap<u32, CountedEntry>;

/// Global resident-byte budget for `COUNTED_COPIES` (32 MiB).
pub(super) const COUNTED_COPIES_CAP: u64 = 32 << 20;

/// Global resident-byte cap for `PREP_SHARED`: `(ram / 128).clamp(64 MiB, 192 MiB)`
/// (`128 MiB` on a 16 GB machine, max `192 MiB` on large machines).
/// `override_mb = Some(0)` means unbounded (for A/B measurements).
pub(super) fn prep_shared_cap_for(ram: u64, override_mb: Option<u64>) -> u64 {
    match override_mb {
        Some(0) => u64::MAX,
        Some(mb) => mb.saturating_mul(1 << 20),
        None => (ram / 128).clamp(64 << 20, 192 << 20),
    }
}

/// Active global byte cap for `PREP_SHARED` (honors `RELAX_PREP_SHARED_MB`, `0` = unbounded).
pub(super) fn prep_shared_cap() -> u64 {
    let cached = crate::run::PREP_SHARED_CAP_OVERRIDE.load(Ordering::Relaxed);
    let override_mb = if cached == u64::MAX {
        let parsed = std::env::var("RELAX_PREP_SHARED_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        // Store `u64::MAX - 1` for "env var unset" so we only query the environment once per run.
        let encoded = match parsed {
            Some(mb) => mb.min(u64::MAX - 2),
            None => u64::MAX - 1,
        };
        crate::run::PREP_SHARED_CAP_OVERRIDE.store(encoded, Ordering::Relaxed);
        parsed
    } else if cached == u64::MAX - 1 {
        None
    } else {
        Some(cached)
    };
    prep_shared_cap_for(crate::stack::physical_memory() as u64, override_mb)
}

/// Approximate resident bytes of one `PrepShared` entry (its metadata vectors plus `raw`/`priced` RIRs).
pub(super) fn prep_shared_entry_bytes(
    bodies: &Vec<(u32, u128, u8)>,
    prepared: &Vec<(u32, u128)>,
    singles: &Vec<(u32, u32, bool)>,
    nounwind: &Vec<(u32, bool)>,
    body: Option<&Prepared>,
) -> u64 {
    let keys = (std::mem::size_of::<PrepShared>()
        + bodies.capacity() * std::mem::size_of::<(u32, u128, u8)>()
        + prepared.capacity() * std::mem::size_of::<(u32, u128)>()
        + singles.capacity() * std::mem::size_of::<(u32, u32, bool)>()
        + nounwind.capacity() * std::mem::size_of::<(u32, bool)>()) as u64;
    let rir = body.map_or(0, |b| {
        crate::memreport::rir_bytes(&b.raw)
            + crate::memreport::rir_bytes(&b.priced)
            + (b.deps.capacity() * std::mem::size_of::<u32>()) as u64
    });
    keys + rir
}

/// Prunes dead `Weak` entries in `BODY_STAMPS` so dropped RIR `ArcInner` control blocks can be freed.
pub(super) fn prune_dead_body_stamps() {
    let mut m = BODY_STAMPS.lock().unwrap_or_else(|e| e.into_inner());
    m.retain(|_, slots| {
        for s in slots.iter_mut() {
            if s.as_ref().is_some_and(|(w, _)| w.strong_count() == 0) {
                *s = None;
            }
        }
        slots[0].is_some() || slots[1].is_some()
    });
    if m.capacity() > 2 * m.len() + 256 {
        m.shrink_to_fit();
    }
}

pub(super) const PREP_SHARED_SHARDS: usize = 64;
pub(super) type PrepBucket = std::sync::Arc<[std::sync::Arc<PrepShared>]>;

struct PrepShardData {
    map: Option<crate::fxhash::HashMap<u32, PrepBucket>>,
    bytes: u64,
}

impl PrepShardData {
    const fn new() -> Self {
        Self { map: None, bytes: 0 }
    }
}

#[repr(align(64))]
struct PrepShard(std::sync::RwLock<PrepShardData>);

impl PrepShard {
    const fn new() -> Self {
        Self(std::sync::RwLock::new(PrepShardData::new()))
    }
}

pub(super) struct PrepSharedCache {
    shards: [PrepShard; PREP_SHARED_SHARDS],
    evicting: AtomicBool,
}

fn sub_sat_atomic(bytes: &AtomicU64, removed: u64) -> u64 {
    let mut old = bytes.load(Ordering::Relaxed);
    if removed == 0 { return old; }
    loop {
        let new = old.saturating_sub(removed);
        match bytes.compare_exchange_weak(old, new, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return new,
            Err(actual) => old = actual,
        }
    }
}

impl PrepSharedCache {
    pub(super) const fn new() -> Self {
        Self { shards: [const { PrepShard::new() }; PREP_SHARED_SHARDS], evicting: AtomicBool::new(false) }
    }

    #[inline]
    fn shard_idx(slot: u32) -> usize {
        (slot as usize) & (PREP_SHARED_SHARDS - 1)
    }

    /// The immutable bucket outlives its read lock. Validating it may prepare another slot.
    pub(super) fn get_bucket(&self, slot: u32) -> Option<PrepBucket> {
        let g = self.shards[Self::shard_idx(slot)].0.read().unwrap_or_else(|e| e.into_inner());
        g.map.as_ref()?.get(&slot).cloned()
    }

    #[cfg(test)]
    pub(super) fn slot_len(&self, slot: u32) -> usize {
        let g = self.shards[Self::shard_idx(slot)].0.read().unwrap_or_else(|e| e.into_inner());
        g.map.as_ref().and_then(|m| m.get(&slot)).map_or(0, |b| b.len())
    }

    #[cfg(test)]
    pub(super) fn contains_slot(&self, slot: u32) -> bool {
        self.slot_len(slot) > 0
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        let mut entries = 0;
        self.for_each_bucket(|b| entries += b.len());
        entries
    }

    /// Holds one shard read lock during the visit. The visitor must not enter this cache.
    pub(super) fn for_each_bucket(&self, mut visit: impl FnMut(&PrepBucket)) {
        for shard in &self.shards {
            let g = shard.0.read().unwrap_or_else(|e| e.into_inner());
            if let Some(map) = &g.map {
                for bucket in map.values() {
                    visit(bucket);
                }
            }
        }
    }

    pub(super) fn clear(&self) -> u64 {
        let mut freed = 0;
        let maps = self.shards.each_ref().map(|shard| {
            let mut g = shard.0.write().unwrap_or_else(|e| e.into_inner());
            let map = g.map.take();
            let removed = std::mem::take(&mut g.bytes);
            sub_sat_atomic(&crate::run::PREP_SHARED_BYTES, removed);
            freed += removed;
            map
        });
        drop(maps);
        freed
    }

    pub(super) fn insert(&self, slot: u32, entry: std::sync::Arc<PrepShared>, cap: u64) -> bool {
        let bytes = entry.bytes;
        let touched = entry.touched.load(Ordering::Relaxed);
        let (old, total) = {
            let mut g = self.shards[Self::shard_idx(slot)].0.write().unwrap_or_else(|e| e.into_inner());
            let (old, removed) = crate::zone_alloc::kept_with(|| {
                let map = g.map.get_or_insert_with(Default::default);
                let (bucket, removed): (PrepBucket, u64) = match map.get(&slot) {
                    None => (std::sync::Arc::from([entry]), 0),
                    Some(old) => {
                        let skip = old.len().saturating_sub(PREP_SHARED_PER_SLOT - 1);
                        let removed = old[..skip].iter().map(|e| e.bytes).sum();
                        (old[skip..].iter().cloned().chain(std::iter::once(entry)).collect(), removed)
                    }
                };
                (map.insert(slot, bucket), removed)
            });
            g.bytes = g.bytes.saturating_add(bytes).saturating_sub(removed);
            let tracked = &crate::run::PREP_SHARED_BYTES;
            let total = if bytes >= removed {
                let delta = bytes - removed;
                tracked.fetch_add(delta, Ordering::Relaxed) + delta
            } else {
                sub_sat_atomic(tracked, removed - bytes)
            };
            (old, total)
        };
        drop(old);
        cap != u64::MAX && total > cap && self.evict(cap, touched)
    }

    fn evict(&self, cap: u64, touched: u64) -> bool {
        if self.evicting.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            return false;
        }
        struct Eviction<'a>(&'a AtomicBool);
        impl Drop for Eviction<'_> {
            fn drop(&mut self) { self.0.store(false, Ordering::Release); }
        }
        let _eviction = Eviction(&self.evicting);

        let mut total = 0;
        let mut order = Vec::new();
        self.for_each_bucket(|bucket| {
            for e in bucket.iter() {
                total += e.bytes;
                let t = e.touched.load(Ordering::Relaxed);
                if t < touched { order.push((t, e.bytes)); }
            }
        });
        if total <= cap { return false; }
        order.sort_unstable_by_key(|&(t, _)| t);
        let target = (cap / 4).saturating_mul(3);
        let mut cutoff = None;
        for (t, bytes) in order {
            if total <= target { break; }
            cutoff = Some(t);
            total = total.saturating_sub(bytes);
        }
        let Some(cutoff) = cutoff else { return false };
        let mut did_evict = false;
        for shard in &self.shards {
            let mut evicted = Vec::new();
            let mut g = shard.0.write().unwrap_or_else(|e| e.into_inner());
            let Some(map) = &mut g.map else { continue };
            let mut removed = 0;
            let mut empty_keys = Vec::new();
            for (&slot, bucket) in map.iter_mut() {
                let mut mask = 0u64;
                for (i, e) in bucket.iter().enumerate() {
                    // A concurrent hit may change touched. Charge exactly the entries selected here.
                    if e.touched.load(Ordering::Relaxed) <= cutoff {
                        mask |= 1 << i;
                        removed += e.bytes;
                    }
                }
                if mask == 0 { continue; }
                let keep = bucket.len() - mask.count_ones() as usize;
                if keep == 0 {
                    empty_keys.push(slot);
                } else {
                    let survivors = crate::zone_alloc::kept_with(|| {
                        let mut entries = Vec::with_capacity(keep);
                        entries.extend(bucket.iter().enumerate().filter(|(i, _)| mask & (1 << i) == 0).map(|(_, e)| e.clone()));
                        PrepBucket::from(entries)
                    });
                    evicted.push(std::mem::replace(bucket, survivors));
                }
            }
            for slot in empty_keys {
                evicted.push(map.remove(&slot).unwrap());
            }
            if map.is_empty() {
                g.map = None;
            } else if map.capacity() > 2 * map.len() + 32 {
                crate::zone_alloc::kept_with(|| map.shrink_to_fit());
            }
            did_evict |= !evicted.is_empty();
            g.bytes -= removed;
            sub_sat_atomic(&crate::run::PREP_SHARED_BYTES, removed);
            drop(g);
            drop(evicted);
        }
        did_evict
    }
}

pub(super) fn prep_shared_insert(slot: u32, entry: std::sync::Arc<PrepShared>, cap: u64) {
    if PREP_SHARED.insert(slot, entry, cap) {
        prune_dead_body_stamps();
    }
}

/// Inserts a counted copy into `COUNTED_COPIES` and enforces `cap` via dead-`Weak` pruning
/// followed by oldest-touched LRU eviction to `3/4 * cap`.
pub(super) fn counted_copies_insert(slot: u32, base: &std::sync::Arc<relax_backend::rir::Func>, copy: std::sync::Arc<relax_backend::rir::Func>, cap: u64) {
    let bytes = crate::memreport::rir_bytes(&copy);
    let touched = crate::run::COUNTED_COPIES_EPOCH.fetch_add(1, Ordering::Relaxed) + 1;
    let mut evicted: Vec<std::sync::Arc<relax_backend::rir::Func>> = Vec::new();
    let mut did_evict = false;
    {
        let mut g = COUNTED_COPIES.lock().unwrap_or_else(|e| e.into_inner());
        let mut total = if g.is_empty() {
            0
        } else {
            crate::run::COUNTED_COPIES_BYTES.load(Ordering::Relaxed)
        };
        let prev = crate::zone_alloc::kept_with(|| {
            g.insert(slot, CountedEntry { base: std::sync::Arc::downgrade(base), copy, bytes, touched })
        });
        if let Some(old) = prev {
            total = total.saturating_sub(old.bytes);
            evicted.push(old.copy);
        }
        total = total.saturating_add(bytes);
        if cap != u64::MAX && total > cap {
            did_evict = true;
            // First drop entries whose base RIR is already gone.
            g.retain(|_, e| {
                if e.base.strong_count() == 0 && e.touched < touched {
                    total = total.saturating_sub(e.bytes);
                    evicted.push(e.copy.clone());
                    false
                } else {
                    true
                }
            });
            if total > cap {
                let target = (cap / 4).saturating_mul(3);
                let mut order: Vec<(u64, u32, u64)> = g.iter()
                    .filter(|(_, e)| e.touched < touched)
                    .map(|(&k, e)| (e.touched, k, e.bytes))
                    .collect();
                order.sort_unstable_by_key(|x| x.0);
                for (_, k, _) in order {
                    if total <= target {
                        break;
                    }
                    if let Some(old) = g.remove(&k) {
                        total = total.saturating_sub(old.bytes);
                        evicted.push(old.copy);
                    }
                }
            }
            if g.capacity() > 2 * g.len() + 128 {
                crate::zone_alloc::kept_with(|| g.shrink_to_fit());
            }
        }
        crate::run::COUNTED_COPIES_BYTES.store(total, Ordering::Relaxed);
    }
    drop(evicted);
    if did_evict {
        prune_dead_body_stamps();
    }
}

/// Slot `slot`'s body `base` with `counts` on its blocks: the copy made last where the body and
/// the counts are the same, else a new one.
pub(super) fn counted_body(slot: u32, base: &std::sync::Arc<relax_backend::rir::Func>, counts: &[f32]) -> std::sync::Arc<relax_backend::rir::Func> {
    let kept = {
        let mut g = COUNTED_COPIES.lock().unwrap_or_else(|e| e.into_inner());
        g.get_mut(&slot).filter(|x| x.base.as_ptr() == std::sync::Arc::as_ptr(base)).map(|x| {
            x.touched = crate::run::COUNTED_COPIES_EPOCH.fetch_add(1, Ordering::Relaxed) + 1;
            x.copy.clone()
        })
    };
    if let Some(c) = kept {
        if c.blocks.iter().zip(counts).all(|(b, n)| b.count.to_bits() == n.to_bits()) {
            return c;
        }
    }
    // (it outlives this build: out of its job arena)
    let g = crate::zone_alloc::copy_out(|| {
        let mut g = (**base).clone();
        for (b, n) in g.blocks.iter_mut().zip(counts) {
            b.count = *n;
        }
        std::sync::Arc::new(g)
    });
    counted_copies_insert(slot, base, g.clone(), COUNTED_COPIES_CAP);
    g
}

/// (the memory report) the shared preparations and counted copies: (entries, bodies held, their
/// bytes, the entries' key bytes).
pub(crate) fn prep_shared_mem() -> (u64, u64, u64, u64) {
    let (mut entries, mut bodies, mut bytes, mut keys) = (0u64, 0u64, 0u64, 0u64);
    let mut seen = crate::fxhash::HashSet::default();
    PREP_SHARED.for_each_bucket(|v| {
        for e in v.iter() {
            entries += 1;
            keys += (std::mem::size_of::<PrepShared>() + e.bodies.capacity() * std::mem::size_of::<(u32, u128, u8)>() + e.prepared.capacity() * std::mem::size_of::<(u32, u128)>() + e.singles.capacity() * std::mem::size_of::<(u32, u32, bool)>() + e.nounwind.capacity() * std::mem::size_of::<(u32, bool)>()) as u64;
            if let Some(b) = e.body.as_ref().filter(|b| seen.insert(std::sync::Arc::as_ptr(b) as usize)) {
                bodies += 2;
                bytes += crate::memreport::rir_bytes(&b.raw) + crate::memreport::rir_bytes(&b.priced);
            }
        }
    });
    for c in COUNTED_COPIES.lock().unwrap_or_else(|e| e.into_inner()).values() {
        bodies += 1;
        bytes += crate::memreport::rir_bytes(&c.copy);
    }
    (entries, bodies, bytes, keys)
}

/// Preparations kept per slot (callers whose snapshots differ below it)
pub(super) const PREP_SHARED_PER_SLOT: usize = 4;

/// Drops heavy rebuildable compile memos (`PREP_SHARED`, `COUNTED_COPIES`, `BODY_STAMPS`,
/// `bmemo::MEMO`) when background O3 compilation goes idle or hits memory pressure, keeping
/// tiny `FLAT_NOCAP` summaries. Safe while O3 builds are in flight (`Arc`s free when done).
/// Returns approximate tracked bytes released from `PREP_SHARED` and `COUNTED_COPIES`.
pub(crate) fn evict_idle_compile_memos() -> u64 {
    let freed_prep = PREP_SHARED.clear();
    let (counted, freed_counted) = {
        let mut g = COUNTED_COPIES.lock().unwrap_or_else(|e| e.into_inner());
        let freed = crate::run::COUNTED_COPIES_BYTES.swap(0, Ordering::Relaxed);
        (std::mem::take(&mut *g), freed)
    };
    let stamps = std::mem::take(&mut *BODY_STAMPS.lock().unwrap_or_else(|e| e.into_inner()));
    let memo = std::mem::take(&mut *bmemo::MEMO.lock().unwrap_or_else(|e| e.into_inner()));
    let had_other = !stamps.is_empty();
    drop((counted, stamps, memo));
    let total = freed_prep.saturating_add(freed_counted);
    if total == 0 && had_other { 1 } else { total }
}

/// Drops the compile memos that only grow (O3's shared preparations, the back-end memo), by value:
/// a settle rebuild's (they are made again on demand).
pub(crate) fn drop_compile_memos() {
    let _ = PREP_SHARED.clear();
    let counted = {
        let mut g = COUNTED_COPIES.lock().unwrap_or_else(|e| e.into_inner());
        crate::run::COUNTED_COPIES_BYTES.store(0, Ordering::Relaxed);
        std::mem::take(&mut *g)
    };
    let stamps = std::mem::take(&mut *BODY_STAMPS.lock().unwrap_or_else(|e| e.into_inner()));
    let flat = std::mem::take(&mut *FLAT_NOCAP.lock().unwrap_or_else(|e| e.into_inner()));
    let memo = std::mem::take(&mut *bmemo::MEMO.lock().unwrap_or_else(|e| e.into_inner()));
    drop((counted, stamps, flat, memo));
}

/// Strongly connected components of a graph (Tarjan, iterative): callees first.
pub(super) fn sccs(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = edges.len();
    let (mut index, mut low, mut on) = (vec![usize::MAX; n], vec![0; n], vec![false; n]);
    let (mut stack, mut out, mut next): (Vec<usize>, Vec<Vec<usize>>, usize) = (Vec::new(), Vec::new(), 0);
    for s in 0..n {
        if index[s] != usize::MAX { continue; }
        let mut work: Vec<(usize, usize)> = vec![(s, 0)];
        index[s] = next; low[s] = next; next += 1; stack.push(s); on[s] = true;
        while let Some(&mut (v, ref mut ei)) = work.last_mut() {
            if *ei < edges[v].len() {
                let w = edges[v][*ei];
                *ei += 1;
                if index[w] == usize::MAX {
                    index[w] = next; low[w] = next; next += 1; stack.push(w); on[w] = true;
                    work.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
            } else {
                work.pop();
                if let Some(&(p, _)) = work.last() { low[p] = low[p].min(low[v]); }
                if low[v] == index[v] {
                    let mut scc = Vec::new();
                    loop {
                        let w = stack.pop().unwrap();
                        on[w] = false;
                        scc.push(w);
                        if w == v { break; }
                    }
                    out.push(scc);
                }
            }
        }
    }
    out
}

impl<'a> InlineBodies<'a> {
    /// The call graph of the snapshot; nothing is prepared yet (`prepared` prepares on demand).
    pub(super) fn new(options: &'a crate::options::Options, root: u32, snap: &'a [(u32, std::sync::Arc<relax_backend::rir::Func>, u8)], get: &'a dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)>, reads: &'a std::cell::RefCell<Vec<PrepReads>>, single: &'a dyn Fn(u32, u32) -> bool, ro: Option<relax_backend::passes::RoReader>, cfg: &'a relax_codegen::opt::OptCfg, nounwind: &'a dyn Fn(u32) -> bool) -> Self {
        use relax_backend::rir::{Callee, Inst, Term};
        // nodes: the snapshot, deduplicated in order (the lookup takes the first)
        let mut ids: Vec<u32> = Vec::new();
        let mut at = crate::fxhash::HashMap::default();
        let mut snap_of = crate::fxhash::HashMap::default();
        for (c, body, attrs) in snap {
            snap_of.entry(*c).or_insert((body, *attrs));
            if *c != root && !at.contains_key(c) {
                at.insert(*c, ids.len());
                ids.push(*c);
            }
        }
        // every call of every block: a cold block's calls too, since inlining a callee at an invoke
        // turns its cleanup into ordinary code a preparation asks about. A cycle only a cold block
        // closes (recursive drop glue) stays one component; apart, its members' preparations would
        // ask for each other without end. A body with calls only in cold blocks has nothing to prepare.
        let mut inlines = vec![false; ids.len()];
        let edges: Vec<Vec<usize>> = ids.iter().enumerate().map(|(k, &c)| {
            let mut e = Vec::new();
            for b in &snap_of[&c].0.blocks {
                let cold = matches!(b.term, Term::Unreachable | Term::Resume);
                for i in &b.insts {
                    if let Inst::Call(Callee::Fn(x), _, _) | Inst::FnAddr(_, x) = i {
                        if let Some(&n) = at.get(x) {
                            if n != k {
                                inlines[k] |= !cold;
                                if !e.contains(&n) { e.push(n); }
                            }
                        }
                    }
                }
            }
            e
        }).collect();
        let mut node = crate::fxhash::HashMap::default();
        for (ci, comp) in sccs(&edges).iter().enumerate() {
            for &k in comp { node.insert(ids[k], (ci, inlines[k])); }
        }
        InlineBodies { options, root, get, reads, single, ro, cfg, nounwind, node, snap_of, index: Default::default(), caller_has_pgo: false, t1: Tier1Opts::jit() }
    }

    /// The root build has PGO counts (`profile::has_counts`).
    pub(super) fn with_caller_pgo(mut self, has_pgo: bool) -> Self {
        self.caller_has_pgo = has_pgo;
        self
    }

    /// Explicit tier-1 policy knobs (`Tier1Opts::aot_kernel()` disables global `PREP_SHARED`).
    pub(super) fn with_opts(mut self, t1: Tier1Opts) -> Self {
        self.t1 = t1;
        self
    }

    /// Whether `a` and `b` share a call-graph SCC (used when sharing one `InlineBodies` across a unit).
    pub(super) fn in_same_scc(&self, a: u32, b: u32) -> bool {
        a == b || self.node.get(&a).zip(self.node.get(&b)).is_some_and(|(x, y)| x.0 == y.0)
    }

    /// The limits a preparation's growth cap is taken from (`max_admitted_insts_for`).
    fn prep_limits(&self) -> relax_codegen::opt::InlineLimits {
        let mut lim = relax_codegen::opt::InlineLimits::tier1();
        lim.cold_tiny = self.t1.cold_tiny;
        lim.lto = self.t1.lto;
        lim.xcrate = relax_codegen::opt::XCratePolicy::for_options(self.options, true);
        lim
    }

    /// (stamp, attributes) of slot `x`'s snapshot body; (0, 0) when the snapshot has none.
    pub(super) fn read_of(&self, x: u32) -> (u128, u8) {
        self.snap_of.get(&x).map_or((0, 0), |&(a, attrs)| (stamp_of(x, a), attrs))
    }

    fn env_for(&self, attrs: u8) -> PrepEnv {
        let xcrate_cap = if attrs & relax_codegen::opt::ATTR_XCRATE != 0 && self.caller_has_pgo {
            let xcrate = self.prep_limits().xcrate;
            if xcrate.enabled { xcrate.max_hot_insts.max(xcrate.max_spec_insts) } else { 0 }
        } else { 0 };
        (PATCH_EPOCH.load(Ordering::SeqCst), self.ro.as_ref().map_or(0, |r| r.read as usize), self.ro.as_ref().map_or(0, |r| r.ctx), xcrate_cap)
    }

    /// The first thing entry `e` read that this build answers differently (None: it agrees, and
    /// every nounwind question it asked was asked again here). `sub`: a callee's preparation.
    pub(super) fn differs(&self, e: &PrepShared, attrs: u8, sub: &dyn Fn(u32) -> Option<std::sync::Arc<Prepared>>) -> Option<PrepMiss> {
        if e.env != self.env_for(attrs) {
            return Some(PrepMiss::Body);
        }
        for &(x, stamp, attrs) in &e.bodies {
            let now = self.read_of(x);
            if (now.0 == 0) != (stamp == 0) {
                return Some(PrepMiss::Presence);
            }
            if now.1 != attrs {
                return Some(PrepMiss::Attrs);
            }
            if now.0 != stamp {
                return Some(PrepMiss::Body);
            }
        }
        if e.singles.iter().any(|&(o, x, v)| (self.single)(o, x) != v) {
            return Some(PrepMiss::Single);
        }
        if e.prepared.iter().any(|&(x, stamp)| sub(x).map_or(0, |b| b.stamp) != stamp) {
            return Some(PrepMiss::Preparation);
        }
        // (last: an entry refused earlier asks nothing)
        if e.nounwind.iter().any(|&(x, v)| (self.nounwind)(x) != v) {
            return Some(PrepMiss::Body);
        }
        None
    }

    /// (the body to inline, the body that prices it): `c` prepared bottom-up on its first
    /// request; members of one component see each other's snapshot bodies.
    pub(super) fn prepared(&self, c: u32) -> Option<(*const relax_backend::rir::Func, *const relax_backend::rir::Func)> {
        self.get_prepared(c).map(|b| (&b.raw as *const relax_backend::rir::Func, &b.priced as *const relax_backend::rir::Func))
    }

    pub(super) fn get_prepared(&self, c: u32) -> Option<std::sync::Arc<Prepared>> {
        if let Some(r) = self.index.borrow().get(&c) {
            return r.clone();
        }
        let r = ensure_sufficient_stack(|| self.prepare_one(c));
        self.index.borrow_mut().insert(c, r.clone());
        r
    }

    pub(super) fn prepare_one(&self, c: u32) -> Option<std::sync::Arc<Prepared>> {
        let (options, get, single, nounwind) = (self.options, self.get, self.single, self.nounwind);
        let &(comp, calls) = self.node.get(&c)?;
        let (p, attrs) = get(c)?;
        let o1 = unsafe { &*p };
        // a body above the largest size any rule admits (site_rule) is not prepared (one that
        // optimises down into its own rules' range still is: piano_render, brotli_decode)
        let max_insts = relax_codegen::opt::InlineLimits::tier1().always_insts;
        if attrs & relax_codegen::opt::ATTR_COLD != 0 || !calls || relax_codegen::opt::inst_count(o1) > max_insts {
            return None;
        }
        let sub = |x: u32| if self.node.get(&x).is_some_and(|n| n.0 == comp) { None } else { self.get_prepared(x) };
        let stamp = |b: &Option<std::sync::Arc<Prepared>>| b.as_ref().map_or(0, |b| b.stamp);
        // a preparation of this slot whose reads this snapshot answers the same way, newest first
        let (mut shared, mut miss) = (None, None);
        if self.t1.shared_prep {
            if let Some(entries) = PREP_SHARED.get_bucket(c) {
                for e in entries.iter().rev() {
                    match self.differs(e, attrs, &sub) {
                        None => {
                            shared = Some(e.clone());
                            break;
                        }
                        Some(why) => {
                            miss.get_or_insert(why);
                        }
                    }
                }
            }
            if shared.is_none() {
                if let Some(why) = miss {
                    TIER1_PREP[4].fetch_add(1, Ordering::Relaxed);
                    TIER1_PREP[PREP_WHY + why as usize].fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        let verify = self.t1.shared_prep && shared.is_some() && prep_verify();
        if let Some(e) = shared.as_ref().filter(|_| !verify) {
            let epoch = crate::run::PREP_SHARED_EPOCH.fetch_add(1, Ordering::Relaxed) + 1;
            e.touched.store(epoch, Ordering::Relaxed);
            TIER1_PREP[3].fetch_add(1, Ordering::Relaxed);
            return e.body.clone();
        }
        self.reads.borrow_mut().push(PrepReads { bodies: vec![c], ..Default::default() });
        let sub_prepared = |x: u32| {
            let b = sub(x);
            if let Some(r) = self.reads.borrow_mut().last_mut() { r.prepared.push((x, stamp(&b))); }
            b.map(|b| (&b.raw as *const relax_backend::rir::Func, &b.priced as *const relax_backend::rir::Func))
        };
        let single_rec = |o: u32, x: u32| {
            let v = single(o, x);
            if self.t1.shared_prep {
                if let Some(r) = self.reads.borrow_mut().last_mut() { r.singles.push((o, x, v)); }
            }
            v
        };
        let asked = std::cell::RefCell::new(Vec::new());
        let recording = |x: u32| {
            let v = nounwind(x);
            if self.t1.shared_prep {
                if let Some(r) = self.reads.borrow_mut().last_mut() { r.bodies.push(x); }
                let mut a = asked.borrow_mut();
                if !a.iter().any(|q: &(u32, bool)| q.0 == x) { a.push((x, v)); }
            }
            v
        };
        let mut f = o1.clone();
        f.baseline = false;
        let mut raw = (relax_backend::rir::Func::new(String::new(), 0), Vec::new());
        let mut stats = prep_inline_stats().then(relax_codegen::opt::InlineStats::default);
        // (a counted callee's preparation prices its own sites by its counts)
        let mut structural = |_: usize, f: &relax_backend::rir::Func| (!options.no_block_freq).then(|| {
            if relax_backend::profile::has_counts(f) { relax_backend::profile::inline_freqs(f).unwrap_or_else(|| inline_structural_freqs(f)) } else { inline_structural_freqs(f) }
        });
        // a preparation only serves while its priced body stays admissible: it grows to the
        // largest size its rules admit, not to a caller's growth room
        let cap = relax_codegen::opt::max_admitted_insts_for(&self.prep_limits(), attrs, self.caller_has_pgo);
        tier1_simplify(options, &mut f, c, &o1.name, get, &sub_prepared, &single_rec, self.ro, self.cfg, &recording, &mut structural, stats.as_mut(), Some(&mut raw), Some(cap), false, None, self.t1);
        let rd = self.reads.borrow_mut().pop().unwrap();
        if self.t1.shared_prep {
            TIER1_PREP[1].fetch_add(1, Ordering::Relaxed);
        }
        if let Some(st) = stats { st.report(&format!("prep:{} (root {})", o1.name, self.root)); }
        let (raw, mut taken) = raw;
        // shared preparations outlive this build: they are copied out of its job arena
        let prepared = (!taken.is_empty()).then(|| {
            // (from the preparations this one asked for, never whatever else the build has
            // prepared by now: a shared preparation and one made again name the same bodies)
            let asked: Vec<u32> = rd.prepared.iter().map(|x| x.0).collect();
            self.expand(&mut taken, Some(&asked));
            let deps: Vec<u32> = taken.into_iter().map(|x| x.0).collect();
            if self.t1.shared_prep {
                crate::zone_alloc::copy_out(|| std::sync::Arc::new(Prepared::new(raw.clone(), f.clone(), deps.clone())))
            } else {
                std::sync::Arc::new(Prepared::new(raw, f, deps))
            }
        });
        if !self.t1.shared_prep {
            return prepared;
        }
        let mut slots = rd.bodies;
        slots.sort_unstable();
        slots.dedup();
        let bodies: Vec<(u32, u128, u8)> = slots.iter().map(|&x| {
            let (s, attrs) = self.read_of(x);
            (x, s, attrs)
        }).collect();
        let mut prepared_reads = rd.prepared;
        prepared_reads.sort_unstable();
        prepared_reads.dedup();
        let mut singles = rd.singles;
        singles.sort_unstable();
        singles.dedup();
        let asked = asked.into_inner();
        if let Some(old) = shared.filter(|_| verify) {
            // RELAX_PREP_VERIFY=1: a shared preparation is made again and compared
            let h = |b: &Option<std::sync::Arc<Prepared>>| b.as_ref().map(|b| (rir_norm_hash(&b.raw), rir_norm_hash(&b.priced), b.deps.clone()));
            if h(&old.body) != h(&prepared) || old.nounwind != asked {
                eprintln!("PREP-VERIFY mismatch {} (root {}): reads {} / {}, nounwind {} / {}", o1.name, self.root, old.bodies.len(), bodies.len(), old.nounwind.len(), asked.len());
            } else {
                TIER1_PREP[3].fetch_add(1, Ordering::Relaxed);
            }
            return prepared;
        }
        let env = self.env_for(attrs);
        let entry = crate::zone_alloc::copy_out(|| {
            let bodies = bodies.clone();
            let prepared_reads = prepared_reads.clone();
            let singles = singles.clone();
            let asked = asked.clone();
            let body = prepared.clone();
            let bytes = prep_shared_entry_bytes(&bodies, &prepared_reads, &singles, &asked, body.as_deref());
            let touched = AtomicU64::new(crate::run::PREP_SHARED_EPOCH.fetch_add(1, Ordering::Relaxed) + 1);
            std::sync::Arc::new(PrepShared { env, bodies, prepared: prepared_reads, singles, body, nounwind: asked, bytes, touched })
        });
        prep_shared_insert(c, entry, prep_shared_cap());
        prepared
    }

    /// Adds the bodies the inlined prepared callees took (hot reload and the cache's
    /// dependency certificates name every body the code was made from). A site that took the
    /// snapshot body instead adds them too: a superset only recompiles more on an edit.
    /// `only`: take them from these slots' preparations alone (None: from every one the build made).
    pub(super) fn expand(&self, inlined: &mut Vec<(u32, usize)>, only: Option<&[u32]>) {
        let mut k = 0;
        while k < inlined.len() {
            let (c, rule) = inlined[k];
            let b = self.index.borrow().get(&c).filter(|_| only.is_none_or(|o| o.contains(&c))).cloned().flatten();
            if let Some(b) = b {
                for &d in &b.deps {
                    if !inlined.iter().any(|x| x.0 == d) { inlined.push((d, rule)); }
                }
            }
            k += 1;
        }
    }
}

/// O3's simplification (both inlining rounds, the pipeline between them, the post-inline
/// slot cleanup): what a caller's build inlines when it takes this function bottom-up.
/// `inlined_only`: receives the body after the first inlining round, before any optimisation,
/// with the callees that round inlined.
pub(super) fn tier1_simplify(options: &crate::options::Options, func: &mut relax_backend::rir::Func, id: u32, name: &str, get: &dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)>, prepared: &dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, *const relax_backend::rir::Func)>, single: &dyn Fn(u32, u32) -> bool, ro: Option<relax_backend::passes::RoReader>, cfg: &relax_codegen::opt::OptCfg, nounwind: &dyn Fn(u32) -> bool, frequencies: &mut dyn FnMut(usize, &relax_backend::rir::Func) -> Option<Vec<f32>>, mut inline_stats: Option<&mut relax_codegen::opt::InlineStats>, inlined_only: Option<&mut (relax_backend::rir::Func, Vec<(u32, usize)>)>, growth_cap: Option<usize>, hot: bool, outline: OutlineRequest<'_>, t1: Tier1Opts) -> Vec<(u32, usize)> {
    compile_checkpoint();
    let mut limits = relax_codegen::opt::InlineLimits::tier1_for(func, hot);
    // explicit policy knobs: wasm export (size-first cold sites) or bare-metal AOT kernel (LTO)
    limits.cold_tiny = t1.cold_tiny;
    limits.lto = t1.lto;
    // PGO-budgeted cross-crate lifting: root builds only (a preparation keeps every wall)
    limits.xcrate = relax_codegen::opt::XCratePolicy::for_options(options, inlined_only.is_none());
    if let (Some(cap), Some(g)) = (growth_cap, limits.growth_limit.as_mut()) {
        *g = (*g).min(cap.max(relax_codegen::opt::inst_count(func)));
    }
    let mut inlined: Vec<(u32, usize)> = Vec::new();
    if cfg.inline {
        let ti = relax_backend::stats::pass_clock();
        let freqs = frequencies(0, func);
        for (c, rule) in relax_codegen::opt::inline_calls_ordered(options, func, id, get, prepared, single, nounwind, &limits, freqs.as_deref(), inline_stats.as_deref_mut()) {
            // a single-caller body moved into this fn: the second round's ceiling includes it
            // and its own room (opt::single_room)
            if rule == relax_codegen::opt::RULE_SINGLE {
                if let (Some(g), Some((p, _))) = (limits.growth_limit.as_mut(), get(c)) {
                    let n = relax_codegen::opt::inst_count(unsafe { &*p });
                    *g = g.saturating_add(n).saturating_add(relax_codegen::opt::single_room(options, n));
                }
            }
            if !inlined.iter().any(|x| x.0 == c) {
                inlined.push((c, rule));
            }
        }
        // the code must not depend on the order the sites were taken in
        relax_backend::passes::renumber_rpo(func);
        relax_backend::stats::pass_time(5, ti);
        // a live session's root build: its copies run unguarded in a fast half whose exits leave
        // for a patched path once a patch moved the build's copy version, before the pipeline sees
        // a guard's slow call (relax_codegen::patched); RELAX_OPT=-patchedpath keeps the
        // guards (bisection)
        if inlined_only.is_none() && options.live && !relax_backend::stats::opt_off(options, "-patchedpath") {
            let split = if let Some((kind, part)) = outline {
                relax_codegen::patched::split_patched_path_with_layout(options, func, get).map(|(st, layout)| {
                    match layout.and_then(|l| relax_codegen::patched::extract_patched_part(func, l, kind)) {
                        Ok(p) => *part = Some(p),
                        Err(why) => outline_stat("refused", why, 0),
                    }
                    st
                })
            } else {
                relax_codegen::patched::split_patched_path(options, func, get)
            };
            if let Some(st) = split {
                if relax_codegen::opt::inline_trace(name) {
                    eprintln!("inline-trace {}: patched path: {} exits for copy sites, {} for calls, {} sites covered; {} blocks, {} insts copied; {} slots copied, {} shared; the exits move {} registers and fill {} slots, {} bytes", name, st.site_exits, st.call_exits, st.covered, st.blocks, st.insts, st.cloned, st.shared, st.moved, st.filled, st.fill_bytes);
                }
            }
        }
    }
    if let Some(raw) = inlined_only {
        *raw = (func.clone(), inlined.clone());
    }
    compile_checkpoint();
    opt_pipeline(options, func, ro, cfg, layout_for(options, name), true, nounwind);
    // optimisation exposes calls inlining could not see (a call through a known fn address
    // became a direct call: `.map(GlyphId)`): one more inlining round for them
    if cfg.inline {
        let ti = relax_backend::stats::pass_clock();
        let freqs = frequencies(1, func);
        if let Some(stats) = inline_stats.as_deref() {
            limits.xcrate.caller_budget_insts = limits.xcrate.caller_budget_insts.saturating_sub(stats.xcrate_insts);
        }
        let more = relax_codegen::opt::inline_calls_ordered(options, func, id, get, prepared, single, nounwind, &limits, freqs.as_deref(), inline_stats.as_deref_mut());
        // a split body's exits whose stretch holds no copy a patch must reach (one before a call
        // the round left a call) go
        let pruned = if func.patched_path {
            relax_codegen::patched::prune_exits(options, func, &|s| get(s).is_none_or(|(p, _)| unsafe { &*p }.patch_flag.is_some()))
        } else {
            0
        };
        if pruned > 0 && relax_codegen::opt::inline_trace(name) {
            eprintln!("inline-trace {}: {} exits hold no copy: deleted", name, pruned);
        }
        relax_backend::stats::pass_time(5, ti);
        if more.is_empty() && pruned > 0 {
            relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
        }
        if !more.is_empty() {
            relax_backend::passes::renumber_rpo(func);
            for (c, rule) in more {
                if !inlined.iter().any(|x| x.0 == c) {
                    inlined.push((c, rule));
                }
            }
            relax_backend::passes::simplify(options, func, ro, cfg.imm, cfg.cse);
            // simplify merges the blocks a copy and its reads were split over: forward again
            for _ in 0..2 {
                compile_checkpoint();
                if !(cfg.sroa && (relax_codegen::opt::forward_const_slots(func, ro) | relax_codegen::opt::forward_slot_copies(func) | relax_codegen::opt::forward_slot_dests(func) | relax_codegen::opt::forward_slot_dests_x(options, func, if !t1.shared_prep || export_o3_mode() { EXPORT_DEST_SLOT } else { BIG_SLOT }) | relax_codegen::opt::forward_slot_loads(func))) {
                    break;
                }
                relax_backend::passes::simplify_fold_dce(func, ro, cfg.imm);
            }
        }
    }
    if cfg.sroa && !relax_backend::stats::opt_off(options, "-postinline") {
        if func.patched_path && !relax_backend::stats::opt_off(options, "-unshare") {
            relax_codegen::patched::unshare_fast_slots(func);
            verify_pass(func, "unshare_fast_slots");
        }
        use relax_backend::passes::FuncFeatureMask as Mask;
        if !func.slots.is_empty() && Mask::scan(func).has(Mask::HAS_SLOTS) {
            slot_cleanup(options, func, ro, cfg);
        }
    }
    inlined
}

/// Post-inline cleanup (codegen2's copy-elimination finding + LLVM SROA's whole-slot slicing):
/// small aggregate temporaries the inlined bodies copy through (Option payloads, sret results)
/// are forwarded from 32 bytes up, then groups copied in and out are tiled into registers;
/// later wider loads of narrower stores otherwise fail store forwarding (layout_widgets). Runs
/// after inlining and again after full unrolling.
pub(super) fn slot_cleanup(options: &crate::options::Options, func: &mut relax_backend::rir::Func, ro: Option<relax_backend::passes::RoReader>, cfg: &relax_codegen::opt::OptCfg) {
    use relax_backend::passes::{slot_scan, SlotScan};
    use relax_codegen::opt;

    fn run(f: &mut relax_backend::rir::Func, scan: &mut Option<SlotScan>,
           pass: impl FnOnce(&mut relax_backend::rir::Func, Option<&SlotScan>) -> bool) -> bool {
        let sc = scan.get_or_insert_with(|| slot_scan(f));
        let changed = pass(f, Some(sc));
        if changed { *scan = None; }
        changed
    }

    for _ in 0..3 {
        compile_checkpoint();
        // merge_copy_runs can scan a sanitized copy of the input. Share only subsequent scans.
        let mut changed = !relax_backend::stats::opt_off(options, "-copyruns") && opt::merge_copy_runs(func);
        let mut scan = None;
        changed |= run(func, &mut scan, opt::dead_slot_stores_with_scan);
        changed |= run(func, &mut scan, opt::forward_slot_dests_with_scan);
        changed |= run(func, &mut scan, |f, sc| opt::forward_slot_dests_x_with_scan(options, f, 32, sc));
        if !relax_backend::stats::opt_off(options, "-slotcoal") {
            let prefix = !relax_backend::stats::opt_off(options, "-slotprefix");
            changed |= run(func, &mut scan, |f, sc| opt::coalesce_slot_copies_with_scan(f, prefix, sc));
        }
        changed |= run(func, &mut scan, opt::split_wide_slot_accesses_with_scan);
        if opt::sroa_post_inline(func) {
            scan = None;
            changed = true;
        }
        if !changed { break; }
        run(func, &mut scan, opt::forward_slot_copies_with_scan);
        run(func, &mut scan, opt::forward_slot_loads_with_scan);
        relax_backend::passes::simplify(options, func, ro, cfg.imm, false);
    }
}
