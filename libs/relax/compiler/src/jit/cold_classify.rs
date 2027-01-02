//! Cold paths for precompilation. Slot labels are for display and can omit the
//! trait's path, use an alias, or describe a generated adapter.

use super::{aot_class, hot_promote, DefId, DefKind, FnKey, Ordering, Program, ShimKind, TyKind, Unit};
use crate::program::NO_DEF;
use relax_backend::rir::Func;

// Check the interface shared by the precompiler and the optimizer.
const _: fn(&Unit, u32) -> bool = is_cold_for_precompile;
const _: fn(&Unit, u32, &Func) -> bool = is_cold_precompile_body;
const _: fn(&Unit, &Func) -> bool = is_cold_rir_sink;

/// Source decision for callers without a lowering. A `-> !` signature is not enough
/// (it can be an event loop): only the body tells.
pub(super) fn is_cold_for_precompile(u: &Unit, id: u32) -> bool {
    classify(u, id, None)
}

/// Use this when the lowering is available. The sink test alone cannot see
/// source overrides.
pub(super) fn is_cold_precompile_body(u: &Unit, id: u32, raw: &Func) -> bool {
    classify(u, id, Some(raw))
}

/// Closures name a parent slot. Adapters can instead name a closure definition
/// or a function item behind the call trait. Never infer a dynamic pointer's target.
fn owner(u: &Unit, mut id: u32) -> Option<DefId> {
    let len = u.fns.len();
    for _ in 0..len {
        if id as usize >= len { break; }
        let mut d = match u.fns[id as usize].key() {
            FnKey::Inst(d, _) => *d,
            FnKey::Closure(_, _, parent) => {
                if *parent == id { break; }
                id = *parent;
                continue;
            }
            FnKey::Shim(shim) => match shim.kind {
                ShimKind::VTable(d) | ShimKind::Reify(d, _) => d,
                ShimKind::ClosureOnce { closure, .. } => closure,
                ShimKind::FnPtr(_, t) => match u.tcx.tys.kind(t) {
                    TyKind::FnDef(d, ..) => *d,
                    _ => return None,
                },
                ShimKind::DropGlue(..) | ShimKind::Clone(..) | ShimKind::FnPtrAsPtr(..) | ShimKind::FnPtrFromPtr(..) => return None,
            },
            FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => return None,
        };
        while d != NO_DEF && u.prog.def(d).kind == DefKind::Closure { d = u.prog.def(d).parent; }
        return (d != NO_DEF).then_some(d);
    }
    None
}

/// Whether hot code calls slot `id`, or this run found it hot. A closure is as hot as its owner.
/// Only for a slot with an `owner`, whose closure chain ends.
fn runs_hot(u: &Unit, mut id: u32) -> bool {
    loop {
        let f = &u.fns[id as usize];
        if f.is_hot_hint(Ordering::Relaxed) || hot_promote::promoted(u, id) { return true; }
        let FnKey::Closure(_, _, parent) = *f.key() else { return false };
        id = parent;
    }
}

/// `#[relax(hot)]` or a level on the function or anything around it: `aot_class::is_marked` for a
/// target that may have no slot (a reification shim).
fn marked_hot(p: &Program, mut d: DefId) -> bool {
    loop {
        let def = p.def(d);
        let f = &p.files[def.file as usize];
        let on_item = || aot_class::level(f, f.ast.list(f.ast.item(def.item).attrs)) >= 2;
        let here = match def.kind {
            DefKind::Fn | DefKind::AssocFn | DefKind::Impl | DefKind::Trait => on_item(),
            DefKind::Mod => {
                let root = p.mods[p.crates[def.krate as usize].root_mod as usize].def == d;
                // A crate's root, a block's scope and a synthesized module have no item, and a
                // module's own file can hold the mark too.
                (!root && f.ast.has_item(def.item) && p.item_defs.get(&(def.file, def.item.0)) == Some(&d) && on_item())
                    || p.mods.get(def.sub as usize).is_some_and(|m| (root || m.file != def.file) && {
                        let f = &p.files[m.file as usize];
                        aot_class::level(f, &f.ast.root_attrs) >= 2
                    })
            }
            _ => false,
        };
        if here { return true; }
        if def.parent == d || def.parent == NO_DEF { return false; }
        d = def.parent;
    }
}

/// Hot marks win over everything that makes a function cold. They are read last: few functions
/// get that far.
fn classify(u: &Unit, id: u32, raw: Option<&Func>) -> bool {
    owner(u, id).is_some_and(|d| looks_cold(u, d, raw) && !runs_hot(u, id) && !marked_hot(&u.prog, d))
}

fn looks_cold(u: &Unit, d: DefId, raw: Option<&Func>) -> bool {
    let p = &u.prog;
    let def = p.def(d);
    if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn) { return false; }
    let name = p.name(d);
    let parent = def.parent;
    let imp = def.kind == DefKind::AssocFn && p.def(parent).kind == DefKind::Impl;

    let explicit = || {
        let f = &p.files[def.file as usize];
        crate::lang_items::has_attr(p, def.file, f.ast.list(f.ast.item(def.item).attrs), "cold")
    };
    match name {
        "drop" | "drop_in_place" => return explicit(),
        "exact_to_string" | "alloc_or_abort" | "panicking" | "panic_depth_step" => return false,
        _ => {}
    }

    if def.kind == DefKind::AssocFn {
        let row = if imp { u.tcx.impl_row(p, parent) } else { None };
        let tr = if imp { row.and_then(|r| r.trait_def()) } else { Some(parent) };
        if let Some(t) = tr {
            // Both the derive expansion and manual impls resolve to this trait
            // definition. A virtual call's shim can name its declaration directly.
            match (p.name(t), name) {
                ("Debug", _) if in_core_fmt(u, t) => return true,
                ("Display", "fmt") if in_core_fmt(u, t) => return false,
                // `Write` in any module: core::fmt's and std::io's both carry ordinary output.
                ("Write", "write_str" | "write_fmt") | ("ToString", "to_string") => return false,
                _ => {}
            }
        }
        if let Some(r) = row.filter(|_| def.krate == u.core_crate || name == "finish") {
            if let TyKind::Adt(adt, ..) = *u.tcx.tys.kind(r.self_ty) {
                if name == "finish" && p.name(adt) == "StackBuf" { return false; }
                if p.def(adt).krate == u.core_crate && debug_helper(u, adt, name) { return true; }
            }
        }
    }

    // A closure or adapter of a diverging function gets no shortcut: it can be the
    // work an event loop does each turn. Its own body decides.
    explicit() || std_failure(u, d) || raw.is_some_and(|raw| is_cold_rir_sink(u, raw))
}

/// The defining module, independent of imports and of the spelling at the impl.
fn in_core_fmt(u: &Unit, d: DefId) -> bool {
    let p = &u.prog;
    let def = p.def(d);
    if def.krate != u.core_crate || def.parent == NO_DEF || p.name(def.parent) != "fmt" { return false; }
    let root = p.mods[p.crates[u.core_crate as usize].root_mod as usize].def;
    p.def(def.parent).parent == root && p.name(root) == "core"
}

fn debug_helper(u: &Unit, adt: DefId, name: &str) -> bool {
    let p = &u.prog;
    match p.name(adt) {
        "DebugStruct" | "DebugTuple" | "DebugList" | "DebugMap" | "DebugSet" | "DebugInner" => {
            let m = p.def(adt).parent;
            in_core_fmt(u, adt) || (p.name(m) == "builders" && in_core_fmt(u, m))
        }
        "Error" => in_core_fmt(u, adt),
        "Formatter" => name.starts_with("debug_") && in_core_fmt(u, adt),
        _ => false,
    }
}

/// The standard library's failure helpers by name, those that return included. An application's
/// `is_failed` or `panic_button_draw` can be hot, so names say nothing outside it.
fn std_failure(u: &Unit, d: DefId) -> bool {
    let p = &u.prog;
    let def = p.def(d);
    let krate = p.syms.str(p.crates[def.krate as usize].name);
    if !matches!(krate, "core" | "alloc" | "std") { return false; }
    let name = p.name(d);
    if matches!(name, "slice_error_fail" | "capacity_overflow" | "panic" | "abort")
        || name.starts_with("assert_failed") || name.ends_with("_failed")
        || name.starts_with("panic_") || name.starts_with("begin_panic")
        || name.starts_with("index_fail") || name.starts_with("unreachable_")
    { return true; }
    let mut m = def.parent;
    if name == "handle_error" && m != NO_DEF && p.name(m) == "raw_vec" { return true; }
    let root = p.mods[p.crates[def.krate as usize].root_mod as usize].def;
    while m != NO_DEF && m != root {
        let parent = p.def(m).parent;
        if parent == root {
            return match p.name(m) {
                "panicking" => true,
                "backtrace" => krate == "std",
                "hint" => krate == "core" && name == "cold_path",
                "fmt" => krate == "core" && name.starts_with("debug_") && name.ends_with("_new"),
                _ => false,
            };
        }
        m = parent;
    }
    false
}

/// Whether every path from the entry ends in a trap or an unwind. In raw RIR a trap or a call
/// returning `!` ends in Unreachable, and a tail call still has a return. A reachable cycle can be
/// an event loop, even if another edge can unwind.
pub(super) fn is_cold_rir_sink(_u: &Unit, raw: &Func) -> bool {
    const SMALL: usize = 64;
    match raw.blocks.len() {
        0 => false,
        n if n <= SMALL => only_diverges(raw, &mut [Visit::New; SMALL], &mut [0; SMALL]),
        n => only_diverges(raw, &mut vec![Visit::New; n], &mut vec![0; n]),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Visit { New, Open, Done }

/// Depth first from the entry, up to the first return or cycle. `path` holds the open blocks; both
/// slices have room for every block. A block's successors are looked through again after each one:
/// raw RIR has at most two (`Switch` comes later).
fn only_diverges(raw: &Func, visit: &mut [Visit], path: &mut [u32]) -> bool {
    visit[0] = Visit::Open;
    path[0] = 0;
    let mut depth = 0;
    loop {
        let b = path[depth] as usize;
        let term = raw.blocks[b].term;
        if term.is_ret() { return false; }
        match term.succs(&raw.ops).find(|&s| visit[s as usize] != Visit::Done) {
            Some(s) if visit[s as usize] == Visit::Open => return false,
            Some(s) => {
                visit[s as usize] = Visit::Open;
                depth += 1;
                path[depth] = s;
            }
            None => {
                visit[b] = Visit::Done;
                if depth == 0 { return true; }
                depth -= 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit::{tests::unit_of, tier_up::synthetic_inline_tests::test_unit, ShimInstance};
    use crate::owner::{call, Class};
    use relax_backend::rir::{Callee, Term, VReg};

    fn method(u: &Unit, ty: &str, name: &str) -> DefId {
        let p = &u.prog;
        let sym = p.syms.get(name).unwrap();
        p.defs.iter().enumerate().find_map(|(i, def)| {
            if def.kind != DefKind::AssocFn || def.name != sym { return None; }
            let t = u.tcx.impl_self(p, def.parent)?;
            let TyKind::Adt(d, ..) = *u.tcx.tys.kind(t) else { return None };
            (p.name(d) == ty || (ty.contains("::") && p.def_path(d) == ty)).then_some(DefId(i as u32))
        }).unwrap_or_else(|| panic!("missing {ty}::{name}"))
    }

    fn body(terms: &[Term]) -> Func {
        let mut f = Func::new(String::new(), 0);
        for &term in terms { f.blocks.push_empty(term, 0, -1.0); }
        f
    }

    #[test]
    fn debug_uses_trait_identity_and_follows_adapters() {
        isolated_test!(debug_uses_trait_identity_and_follows_adapters);
        crate::borrowck::lazy::disable_gandalf();
        let src = r#"
            use core::fmt::{Debug as Inspect, Formatter, Result};
            #[derive(Debug)] pub struct Derived(u32);
            pub struct Manual;
            impl Inspect for Manual {
                fn fmt(&self, _: &mut Formatter<'_>) -> Result { (|| (|| Ok(()))())() }
            }
            pub struct Hot;
            impl core::fmt::Debug for Hot {
                #[relax(hot)] fn fmt(&self, _: &mut Formatter<'_>) -> Result { Ok(()) }
            }
            pub struct Screen;
            impl core::fmt::Display for Screen {
                #[cold] fn fmt(&self, _: &mut Formatter<'_>) -> Result { Ok(()) }
            }
            pub struct Text;
            impl ToString for Text {
                #[cold] fn to_string(&self) -> String { String::new() }
            }
            pub struct Writer;
            impl core::fmt::Write for Writer {
                #[cold] fn write_str(&mut self, _: &str) -> Result { Ok(()) }
                #[cold] fn write_fmt(&mut self, _: core::fmt::Arguments<'_>) -> Result { Ok(()) }
            }
            pub struct Resource;
            impl Drop for Resource { fn drop(&mut self) {} }
            pub struct Rare;
            impl Drop for Rare { #[cold] fn drop(&mut self) {} }
            pub mod fmt {
                pub trait Debug { fn fmt(&self); }
                pub struct Lookalike;
                impl Debug for Lookalike { fn fmt(&self) {} }
                pub struct DebugStruct;
                impl DebugStruct { pub fn field_count(&self) {} }
            }
            pub fn format_widget() {}
        "#;
        let (u, [widget]) = test_unit(src, ["format_widget"], false, &[]);
        call(Class::Program, || {
            let slot = |d| u.fn_id(FnKey::Inst(d, Vec::new()));
            let shim = |kind| u.fn_id(FnKey::Shim(ShimInstance { kind, args: Vec::new() }));
            let trap = body(&[Term::Unreachable]);
            assert!(!is_cold_for_precompile(&u, widget));
            for (ty, name) in [("Lookalike", "fmt"), ("DebugStruct", "field_count")] {
                assert!(!is_cold_for_precompile(&u, slot(method(&u, ty, name))));
            }
            for (ty, name, cold) in [
                ("Derived", "fmt", true), ("Manual", "fmt", true), ("Hot", "fmt", false),
                ("Screen", "fmt", false), ("Text", "to_string", false),
                ("Writer", "write_str", false), ("Writer", "write_fmt", false),
                ("Resource", "drop", false), ("Rare", "drop", true),
                ("StackBuf", "finish", false), ("StackBuf", "write_str", false),
                ("DebugStruct", "finish", true), ("Formatter", "debug_tuple", true),
                ("core::fmt::Error", "clone", true),
            ] {
                let d = method(&u, ty, name);
                let id = slot(d);
                assert_eq!(is_cold_for_precompile(&u, id), cold, "{ty}::{name}");
                assert_eq!(is_cold_for_precompile(&u, shim(ShimKind::Reify(d, None))), cold, "reify {ty}::{name}");
                assert_eq!(is_cold_precompile_body(&u, id, &trap), cold, "trap in {ty}::{name}");
            }
            for ty in ["DebugTuple", "DebugList", "DebugMap", "DebugSet", "DebugInner"] {
                assert!(is_cold_for_precompile(&u, slot(method(&u, ty, "finish"))), "{ty}");
            }
            for (tr, cold) in [("Debug", true), ("Display", false)] {
                let fmt = u.core_path(&["fmt", tr, "fmt"]).unwrap();
                assert_eq!(is_cold_for_precompile(&u, shim(ShimKind::VTable(fmt))), cold, "dyn {tr}");
            }
            for (path, cold) in [
                ("core::hint::cold_path", true), ("core::panicking::assert_failed", true),
                ("core::option::unwrap_failed", true), ("core::result::unwrap_failed", true),
                ("core::heap::alloc_or_abort", false), ("core::string::exact_to_string", false),
                ("std::thread::panicking", false), ("std::sys::rt::imp::panicking", false),
                ("std::panic::panic_depth_step", false),
            ] {
                let sym = u.prog.syms.get(path.rsplit("::").next().unwrap()).unwrap();
                let d = u.prog.defs.iter().enumerate().find_map(|(i, def)| {
                    let d = DefId(i as u32);
                    (def.name == sym && u.prog.def_path(d) == path).then_some(d)
                }).unwrap_or_else(|| panic!("missing {path}"));
                assert_eq!(is_cold_for_precompile(&u, slot(d)), cold, "{path}");
                assert_eq!(is_cold_precompile_body(&u, slot(d), &trap), cold, "trap in {path}");
            }
            let manual = method(&u, "Manual", "fmt");
            let call_once = u.core_path(&["ops", "FnOnce", "call_once"]).unwrap();
            let item = u.tcx.tys.intern(TyKind::FnDef(manual, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
            assert!(is_cold_for_precompile(&u, shim(ShimKind::FnPtr(call_once, item))));
            let file = u.prog.def(manual).file;
            let exprs = crate::program::closure_exprs(&u.prog, manual);
            assert_eq!(exprs.len(), 2);
            let mut parent = slot(manual);
            for e in exprs {
                parent = u.fn_id(FnKey::Closure(file, e, parent));
                assert!(is_cold_for_precompile(&u, parent));
                let node = crate::def_collector::NodeId::Closure(crate::ast::ExprId(e));
                let closure = u.prog.node_def_in_owner_ensure(manual, file, node).unwrap();
                assert!(is_cold_for_precompile(&u, shim(ShimKind::ClosureOnce { call_once, closure, track_caller: false })));
            }
        });
    }

    #[test]
    fn failure_helpers_and_explicit_overrides() {
        isolated_test!(failure_helpers_and_explicit_overrides);
        let src = r#"#![no_std]
            pub mod panicking { pub fn report() {} }
            pub mod backtrace { pub mod stack { pub fn frames() {} } }
            pub mod raw_vec { pub fn handle_error() {} }
            pub mod rt { pub fn panic_bounds_check() {} }
            pub fn assert_failed() {} pub fn assert_failed_inner() {}
            pub fn unwrap_failed() {} pub fn expect_failed() {} pub fn parse_failed() {}
            pub fn begin_panic_handler() {} pub fn slice_error_fail() {} pub fn index_fail_len() {}
            pub fn capacity_overflow() {} pub fn unreachable_fmt() {}
            #[cold] pub fn rare() { (|| ())() }
            pub fn diverges() -> ! { loop {} }
            #[cold] #[relax(O3)] pub fn panic_marked() {}
            pub struct S;
            #[relax(O3, always)] impl S { #[cold] pub fn forced() {} }
            pub mod panic { #[cold] pub fn panic_depth_step() {} }
            #[cold] pub fn alloc_or_abort() {} #[cold] pub fn exact_to_string() {}
            pub fn drop_in_place() {} pub fn fmt() {} pub fn catch_panic() {}
            pub fn check_failed_count() {} pub fn handle_errors() {}
        "#;
        let cold = ["rare", "report", "frames", "handle_error", "panic_bounds_check",
            "assert_failed", "assert_failed_inner", "unwrap_failed", "expect_failed", "parse_failed",
            "begin_panic_handler", "slice_error_fail", "index_fail_len", "capacity_overflow", "unreachable_fmt"];
        let hot = ["panic_marked", "forced", "panic_depth_step", "alloc_or_abort", "exact_to_string", "drop_in_place"];
        let normal = ["diverges", "fmt", "catch_panic", "check_failed_count", "handle_errors"];
        let names = [cold.as_slice(), &hot, &normal].concat();
        let (u, ids) = unit_of("std", src, &names, false);
        call(Class::Program, || {
            for (i, &id) in ids.iter().enumerate() {
                assert_eq!(is_cold_for_precompile(&u, id), i < cold.len(), "{}", names[i]);
            }
            let trap = body(&[Term::Unreachable]);
            // The body decides for a `-> !` function of the standard library too.
            let diverges = ids[cold.len() + hot.len()];
            assert!(is_cold_precompile_body(&u, diverges, &trap));
            assert!(!is_cold_precompile_body(&u, diverges, &body(&[Term::Jump(0)])));
            for &id in &ids[cold.len()..cold.len() + hot.len()] {
                assert!(!is_cold_precompile_body(&u, id, &trap), "{}", u.fns[id as usize].name());
            }
            let rare = owner(&u, ids[0]).unwrap();
            let expr = crate::program::closure_exprs(&u.prog, rare)[0];
            assert!(is_cold_for_precompile(&u, u.fn_id(FnKey::Closure(u.prog.def(rare).file, expr, ids[0]))));
        });
    }

    /// A mark on anything around a function, and what the run found, win over every cold sign.
    #[test]
    fn enclosing_marks_and_runtime_heat_stay_hot() {
        isolated_test!(enclosing_marks_and_runtime_heat_stay_hot);
        crate::borrowck::lazy::disable_gandalf();
        let src = r#"
            use core::fmt::{Debug, Formatter, Result};
            #[relax(hot)] pub mod outer {
                #[derive(Debug)] pub struct Derived(u32);
                pub mod deep {
                    pub struct Manual;
                    impl core::fmt::Debug for Manual {
                        fn fmt(&self, _: &mut core::fmt::Formatter<'_>) -> core::fmt::Result { (|| Ok(()))() }
                    }
                }
                #[cold] pub fn in_mod() {}
            }
            pub mod inner { #![relax(O3)] #[cold] pub fn in_inner() {} }
            #[relax(hot)] pub fn on_fn() { #[cold] fn in_fn() {} in_fn() }
            #[relax(hot)] pub trait Marked { #[cold] fn provided(&self) {} }
            pub struct Beside;
            impl Debug for Beside { fn fmt(&self, _: &mut Formatter<'_>) -> Result { Ok(()) } }
            #[cold] pub fn rare() { (|| ())() }
        "#;
        let (u, [in_mod, in_inner, in_fn, provided, rare]) =
            test_unit(src, ["in_mod", "in_inner", "in_fn", "provided", "rare"], false, &[]);
        call(Class::Program, || {
            let trap = body(&[Term::Unreachable]);
            let cold = |id| {
                let cold = is_cold_for_precompile(&u, id);
                assert_eq!(is_cold_precompile_body(&u, id, &trap), cold, "{}", u.fns[id as usize].name());
                cold
            };
            let closure = |id| {
                let d = owner(&u, id).unwrap();
                u.fn_id(FnKey::Closure(u.prog.def(d).file, crate::program::closure_exprs(&u.prog, d)[0], id))
            };
            for id in [in_mod, in_inner, in_fn, provided] {
                assert!(!cold(id) && aot_class::is_marked(&u, id), "{}", u.fns[id as usize].name());
            }
            for (ty, is_cold) in [("Derived", false), ("Manual", false), ("Beside", true)] {
                let d = method(&u, ty, "fmt");
                let id = u.fn_id(FnKey::Inst(d, Vec::new()));
                assert_eq!(cold(id), is_cold, "{ty}");
                assert_eq!(aot_class::is_marked(&u, id), !is_cold, "{ty}");
                let reify = u.fn_id(FnKey::Shim(ShimInstance { kind: ShimKind::Reify(d, None), args: Vec::new() }));
                assert_eq!(cold(reify), is_cold, "reify {ty}");
            }
            assert!(!cold(closure(u.fn_id(FnKey::Inst(method(&u, "Manual", "fmt"), Vec::new())))));

            let (f, turn) = (&u.fns[rare as usize], closure(rare));
            assert!(cold(rare) && cold(turn));
            f.set_hot_hint(true, Ordering::Relaxed);
            assert!(!cold(rare) && !cold(turn));
            f.set_hot_hint(false, Ordering::Relaxed);
            f.set_promoted(true, Ordering::Release);
            assert!(!cold(rare) && !cold(turn));
            f.set_promoted(false, Ordering::Release);
            assert!(cold(rare) && cold(turn));
        });

        let (u, ids) = unit_of("hot_crate", "#![no_std] #![relax(hot)] pub mod m { #[cold] pub fn rare() {} }", &["rare"], false);
        call(Class::Program, || assert!(!is_cold_for_precompile(&u, ids[0])));
    }

    /// Outside the standard library only `#[cold]` or the body makes a function cold.
    #[test]
    fn application_names_and_event_loops_stay_hot() {
        isolated_test!(application_names_and_event_loops_stay_hot);
        let src = r#"#![no_std]
            pub fn parse_failed_frames() {} pub fn panic_button_draw() {} pub fn is_failed() {}
            pub fn assert_failed() {} pub fn unwrap_failed() {} pub fn begin_panic_scroll() {}
            pub fn index_fail_rows() {} pub fn unreachable_tiles() {} pub fn slice_error_fail() {}
            pub fn capacity_overflow() {} pub fn abort() {} pub fn panic() {}
            pub mod raw_vec { pub fn handle_error() {} }
            pub mod panicking { pub fn report() {} }
            pub mod backtrace { pub fn frames() {} }
            pub mod hint { pub fn cold_path() {} }
            pub mod fmt { pub fn debug_row_new() {} }
            pub fn run() -> ! { loop { (|| ())() } }
            #[cold] pub fn rare_failed() {}
        "#;
        let names = ["parse_failed_frames", "panic_button_draw", "is_failed", "assert_failed", "unwrap_failed",
            "begin_panic_scroll", "index_fail_rows", "unreachable_tiles", "slice_error_fail", "capacity_overflow",
            "abort", "panic", "handle_error", "report", "frames", "cold_path", "debug_row_new", "run", "rare_failed"];
        let (u, ids) = unit_of("app", src, &names, false);
        call(Class::Program, || {
            let (ret, trap, spin) = (body(&[Term::Ret0]), body(&[Term::Unreachable]), body(&[Term::Jump(0)]));
            let (&rare, hot) = ids.split_last().unwrap();
            assert!(is_cold_for_precompile(&u, rare) && is_cold_precompile_body(&u, rare, &ret));
            for (&id, name) in hot.iter().zip(names) {
                assert!(!is_cold_for_precompile(&u, id), "{name}");
                assert!(!is_cold_precompile_body(&u, id, if name == "run" { &spin } else { &ret }), "{name}");
                assert!(is_cold_precompile_body(&u, id, &trap), "a trap in {name}");
            }
            // What the loop does each turn, directly and through the call adapter.
            let run = *hot.last().unwrap();
            let d = owner(&u, run).unwrap();
            let file = u.prog.def(d).file;
            let expr = crate::program::closure_exprs(&u.prog, d)[0];
            let turn = u.fn_id(FnKey::Closure(file, expr, run));
            assert!(!is_cold_for_precompile(&u, turn) && !is_cold_precompile_body(&u, turn, &ret));
            assert!(is_cold_precompile_body(&u, turn, &trap));
            let node = crate::def_collector::NodeId::Closure(crate::ast::ExprId(expr));
            let closure = u.prog.node_def_in_owner_ensure(d, file, node).unwrap();
            let once = u.fn_id(FnKey::Shim(ShimInstance {
                kind: ShimKind::ClosureOnce { call_once: d, closure, track_caller: false }, args: Vec::new(),
            }));
            assert!(!is_cold_for_precompile(&u, once) && !is_cold_precompile_body(&u, once, &ret));
        });
    }

    #[test]
    fn sinks_require_only_diverging_exits_and_no_reachable_cycles() {
        isolated_test!(sinks_require_only_diverging_exits_and_no_reachable_cycles);
        let (u, ids) = unit_of("sink", "#![no_std] pub fn work() {} pub fn events() -> ! { loop { work(); } }",
            &["work", "events"], false);
        let sink = |terms: &[Term]| is_cold_rir_sink(&u, &body(terms));
        use Term::*;
        assert!(!sink(&[]));
        assert!(sink(&[Unreachable]));
        assert!(sink(&[Jump(2), Ret0, Unreachable, Jump(3)]));
        assert!(sink(&[Invoke(1, 2), Unreachable, Resume]));
        assert!(sink(&[Branch(VReg(0), 2, 3), Resume, Jump(1), Jump(1)]));
        assert!(!sink(&[Invoke(1, 2), Ret0, Resume]));
        assert!(!sink(&[Jump(0)]));
        assert!(!sink(&[Branch(VReg(0), 1, 2), Jump(0), Unreachable]));
        // On both sides of the size that needs the heap: a chain with a side exit in each block.
        for n in [63, 64, 65, 200] {
            let mut chain: Vec<Term> = (1..n).map(|next| Branch(VReg(0), next, n - 1)).collect();
            for (last, cold) in [(Unreachable, true), (Resume, true), (Ret0, false), (Jump(0), false), (Jump(n / 2), false)] {
                chain.push(last);
                assert_eq!(sink(&chain), cold, "{n} blocks, {last:?}");
                chain.pop();
            }
        }
        let mut switch = body(&[Unreachable, Unreachable, Resume]);
        let table = switch.ops.new_switch(relax_backend::rir::SwitchTable::new(0, vec![1, 1], 2));
        switch.blocks[0].term = Switch(VReg(0), table);
        assert!(is_cold_rir_sink(&u, &switch));
        switch.blocks[2].term = Ret0;
        assert!(!is_cold_rir_sink(&u, &switch));
        let mut f = body(&[Jump(0)]);
        f.blocks.at_mut(0).set_insts(vec![f.ops.call(Callee::Fn(ids[0]), [], [])], 0);
        assert!(!is_cold_rir_sink(&u, &f));
        assert!(!is_cold_precompile_body(&u, ids[1], &f));
        f.blocks[0].term = Unreachable;
        assert!(is_cold_precompile_body(&u, ids[0], &f));
        for n in 0..=4 {
            f.blocks[0].term = f.ops.ret(vec![VReg(0); n]);
            assert!(!is_cold_rir_sink(&u, &f), "return arity {n}");
        }
    }
}
