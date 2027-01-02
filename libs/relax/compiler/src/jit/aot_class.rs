//! Ahead-of-time optimization policy for source marks and live promotions (session aot.rs).

use super::*;

/// The pool rank distinguishes streamed and optimized code. Only an explicit
/// request also removes the straight-line inlining limit.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AotClass {
    Streaming,
    Bounded,
    Full,
}

impl AotClass {
    pub(super) fn of(u: &Unit, id: u32) -> Self {
        if u.session.options.aot_full() { return Self::Full; }
        match source_level(u, id) {
            3 | 4 => Self::Full,
            2 => Self::Bounded,
            _ if hot_promote::promoted(u, id) => Self::Bounded,
            _ => Self::Streaming,
        }
    }
}

pub(crate) fn is_full(u: &Unit, id: u32) -> bool {
    AotClass::of(u, id) != AotClass::Streaming
}

pub(crate) fn is_marked(u: &Unit, id: u32) -> bool {
    source_level(u, id) >= 2
}

/// Closures follow their owner and shims their target. Arguments can narrow
/// a marked core algorithm, but never promote unmarked code or glue.
fn source_level(u: &Unit, id: u32) -> u8 {
    match *u.fns[id as usize].key() {
        FnKey::Inst(d, ref args) => {
            let level = def_level(u, d);
            if !cfg!(feature = "makepados") && level >= 2 && !args.is_empty()
                && u.prog.def(d).krate == u.core_crate && !core_args_want_full(u, args) {
                return 0;
            }
            level
        }
        FnKey::Shim(ref shim) => shim_level(u, shim),
        FnKey::Closure(_, _, parent) if parent != id && (parent as usize) < u.fns.len() => source_level(u, parent),
        _ => 0,
    }
}

/// A marked argument wins even alongside a cold one. Library wrappers
/// inherit their contents, including the owner and captures of closures.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Heat { Scalar, Cold, Hot }

const _: () = assert!(std::mem::size_of::<Heat>() == 1 && !std::mem::needs_drop::<Heat>());

fn core_args_want_full(u: &Unit, args: &[TyId]) -> bool {
    args_heat(u, args, 6) != Heat::Cold
}

fn args_heat(u: &Unit, args: &[TyId], depth: u8) -> Heat {
    let mut heat = Heat::Scalar;
    let mut prev = None;
    for &arg in args {
        if prev == Some(arg) { continue; }
        prev = Some(arg);
        heat = heat.max(arg_heat(u, arg, depth));
        if heat == Heat::Hot { break; }
    }
    heat
}

fn origin_heat(u: &Unit, d: DefId) -> Heat {
    use Heat::*;
    if d == crate::program::NO_DEF { return Cold; }
    let p = &u.prog;
    let def = p.def(d);
    // An adapter in core inherits the mark of the algorithm itself.
    // The caller's types and closures determine whether it needs that mark.
    if def.krate != u.core_crate {
        if def_level(u, d) >= 2 { return Hot; }
        let name = p.syms.str(p.crates[def.krate as usize].name);
        if !matches!(name, "std" | "alloc") {
            if p.name(d) == "LiveId" && crate::crates::base_crate_name(name) == "makepad_live_id" { return Scalar; }
            return Cold;
        }
    }
    // Empty enums select algorithms (e.g. the two-way string search
    // strategy) without contributing any values of their own.
    if def.kind == DefKind::Enum {
        let ast = &p.files[def.file as usize].ast;
        if ast.has_item(def.item) {
            if let crate::ast::ItemKind::Enum(r) = &ast.item(def.item).kind {
                if ast.row(*r).variants.len() == 0 { return Scalar; }
            }
        }
    }
    // A library type such as a file or a channel can have state of its
    // own. Only scalar wrappers and the default allocator and hasher
    // inherit their arguments without adding a cold leaf.
    if !matches!(def.kind, DefKind::Struct | DefKind::Union | DefKind::Enum) { return Scalar; }
    match p.name(d) {
        "Option" | "Result" | "Box" | "Vec" | "String" | "Range" | "Iter" | "Global" | "RandomState" | "RawTable" => Scalar,
        _ => Cold,
    }
}

fn arg_heat(u: &Unit, t: TyId, depth: u8) -> Heat {
    use Heat::*;
    if depth == 0 { return Cold; }
    let tys = &u.tcx.tys;
    let child = |ty| arg_heat(u, ty, depth - 1);
    let list = |args| args_heat(u, tys.list(args), depth - 1);
    match *tys.kind(t) {
        TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_)
            | TyKind::Never | TyKind::Const(_) => Scalar,
        TyKind::Ref(_, t, _) | TyKind::Slice(t) => child(t),
        TyKind::Ptr(_, t) | TyKind::Array(t, _) => Cold.max(child(t)),
        TyKind::Tuple(args) => list(args),
        TyKind::Adt(d, args, _) | TyKind::FnDef(d, args, _) => match origin_heat(u, d) {
            Hot => Hot,
            heat => heat.max(list(args)),
        },
        TyKind::Closure(_, _, args) => child(args.parent_args).max(child(args.tupled_upvars_ty)),
        TyKind::FnPtr(args, ret, ..) => Cold.max(list(args)).max(child(ret)),
        TyKind::Alias(_, a) => origin_heat(u, a.kind.def_id()).max(list(a.args)),
        TyKind::Dyn(d, args, bindings, ..) => {
            let mut heat = Cold.max(origin_heat(u, d)).max(list(args));
            for &(_, ty, _) in tys.list(bindings) { heat = heat.max(child(ty)); }
            heat
        }
        TyKind::Foreign(d) => Cold.max(origin_heat(u, d)),
        _ => Cold,
    }
}

fn shim_level(u: &Unit, shim: &ShimInstance) -> u8 {
    use relax_types::instance::ShimKind;
    let called = match shim.kind {
        ShimKind::ClosureOnce { closure, .. } => closure,
        // `call_once` of a fn item: the item is the type that implements the trait.
        ShimKind::FnPtr(_, ty) => match *u.tcx.tys.kind(ty) { TyKind::FnDef(d, ..) => d, _ => return 0 },
        kind => kind.def_id(),
    };
    def_level(u, called)
}

// Definitions are local to one front. A direct-mapped worker memo stays
// allocation-free even on the first lookup. Collisions just repeat the walk.
const LEVEL_SLOTS: usize = 4096;
const _: () = assert!(LEVEL_SLOTS.is_power_of_two() && LEVEL_SLOTS >= 8);

struct DefLevels {
    front: usize,
    epoch: u64,
    slots: [u32; LEVEL_SLOTS],
}

impl Default for DefLevels {
    fn default() -> Self {
        Self { front: 0, epoch: 0, slots: [0; LEVEL_SLOTS] }
    }
}

crate::memo_local! {
    static LEVELS: std::cell::RefCell<DefLevels>;
}

fn def_level(u: &Unit, d: DefId) -> u8 {
    // A live edit can replace an enclosing module's attributes.
    if crate::reload::program_edits() != 0 { return read_level(&u.prog, d); }
    LEVELS.with(|levels| {
        let mut levels = levels.borrow_mut();
        let epoch = u.tcx.collect_epoch.load(Ordering::Relaxed);
        if levels.front != u.front.checker_id || levels.epoch != epoch {
            levels.front = u.front.checker_id;
            levels.epoch = epoch;
            levels.slots.fill(0);
        }
        // The index holds the low bits of the id. Store the rest above
        // level + 1, so a zero word means empty even for an unmarked def.
        let slot = &mut levels.slots[d.0 as usize % LEVEL_SLOTS];
        let tag = d.0 / LEVEL_SLOTS as u32;
        if *slot != 0 && *slot >> 3 == tag { return (*slot & 7) as u8 - 1; }
        let level = read_level(&u.prog, d);
        *slot = (tag << 3) | (level as u32 + 1);
        level
    })
}

fn read_level(prog: &Program, d: DefId) -> u8 {
    let mut at = d;
    loop {
        let def = prog.def(at);
        let file = &prog.files[def.file as usize];
        let here = match def.kind {
            DefKind::Mod => {
                let root = prog.crates.get(def.krate as usize).is_some_and(|c| prog.mods[c.root_mod as usize].def == at);
                // A crate's root, a block's scope and a synthesized module have no item, and a
                // module's own file can hold the mark too.
                let item = if !root && file.ast.has_item(def.item) && prog.item_defs.get(&(def.file, def.item.0)) == Some(&at) {
                    attr_level(file, file.ast.list(file.ast.item(def.item).attrs))
                } else { Mark::None };
                if let Some(m) = prog.mods.get(def.sub as usize).filter(|m| root || m.file != def.file) {
                    let inner = &prog.files[m.file as usize];
                    item.max(attr_level(inner, &inner.ast.root_attrs))
                } else { item }
            }
            DefKind::Fn | DefKind::AssocFn | DefKind::Impl | DefKind::Trait
            | DefKind::Struct | DefKind::Union | DefKind::Enum if file.ast.has_item(def.item) => {
                attr_level(file, file.ast.list(file.ast.item(def.item).attrs))
            }
            _ => Mark::None,
        };
        if here != Mark::None { return here.level(3); }
        if def.parent == at || !prog.has_def(def.parent) { return 0; }
        at = def.parent;
    }
}

/// Where the arguments of attribute `a` start, if it is `relax` by its own name or by a path to it
/// (`relax_attr::relax`).
pub(super) fn relax_args(file: &crate::parser::ParsedFile, a: &crate::ast::Attr) -> Option<usize> {
    let mut last = None;
    let args = (a.toks.lo..a.toks.hi).find(|&k| match file.toks.at(k as usize).kind {
        crate::lexer::T::Ident => { last = Some(k); false }
        crate::lexer::T::PathSep => false,
        _ => true,
    })?;
    last.is_some_and(|k| file.tok_text(k) == "relax").then_some(args as usize)
}

/// The `#[relax(..)]` level of an attribute list (relax_level_toks); 0: none.
pub(super) fn level<'a>(file: &crate::parser::ParsedFile, attrs: impl IntoIterator<Item = &'a crate::ast::Attr>) -> u8 {
    attr_level(file, attrs).level(2)
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Mark { None, O2, Hot, O3, Always }

const _: () = assert!(std::mem::size_of::<Mark>() == 1 && !std::mem::needs_drop::<Mark>());

impl Mark {
    fn level(self, hot: u8) -> u8 {
        match self { Self::None => 0, Self::O2 => 2, Self::Hot => hot, Self::O3 => 3, Self::Always => 4 }
    }
}

// Read the same forms as relax_level_toks without allocating token strings for each instance.
fn attr_level<'a>(file: &crate::parser::ParsedFile, attrs: impl IntoIterator<Item = &'a crate::ast::Attr>) -> Mark {
    attrs.into_iter().find_map(|a| {
        let start = relax_args(file, a)?;
        let end = a.toks.hi as usize;
        if file.toks.at(start).kind != crate::lexer::T::OpenParen { return None; }
        let text = |offset: u32| file.tok_text(start as u32 + offset);
        match end - start {
            3 if text(2) == ")" => match text(1) {
                "hot" => Some(Mark::Hot),
                "O2" => Some(Mark::O2),
                "O3" => Some(Mark::O3),
                _ => None,
            },
            5 if text(1) == "O3" && text(2) == "," && text(3) == "always" && text(4) == ")" => Some(Mark::Always),
            _ => None,
        }
    }).unwrap_or(Mark::None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::owner::{self, Class};

    #[test]
    fn hot_lookups_allocate_nothing() {
        isolated_test!(hot_lookups_allocate_nothing);
        let src = "#![no_std] #![relax(hot)]
            pub fn identity(x: u32) -> u32 { x }
            pub fn wrapper(x: u32) -> u32 { identity(x) }
            pub fn conditional(x: u32) -> u32 { if x == 0 { 1 } else { x } }
            #[relax(O3, always)] pub fn forced() {}
            pub fn generic<T>() {}";
        let (u, ids) = crate::jit::tests::unit_of("hot_lookup", src,
            &["identity", "wrapper", "conditional", "forced", "generic"], false);
        owner::call(Class::Program, || {
            let FnKey::Inst(d, _) = *u.fns[ids[4] as usize].key() else { unreachable!() };
            let tys = &u.tcx.tys;
            let item = tys.intern(TyKind::FnDef(d, tys.mk_list(&[tys.u32_]), crate::types::RegionArgsId::EMPTY));
            let nested = tys.intern(TyKind::Tuple(tys.mk_list(&[tys.u64_, item])));
            let instance = u.fn_id(FnKey::Inst(d, vec![nested]));
            thread_local! { static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
            struct Tracked;
            impl Drop for Tracked {
                fn drop(&mut self) { crate::memstat::set_tracker(None); }
            }
            let _guard = Tracked;
            crate::memstat::set_tracker(Some((|_, _| _ = COUNT.try_with(|c| c.set(c.get() + 1)), |_| {})));
            let before = COUNT.get();
            drop(std::hint::black_box(vec![1u8]));
            assert_eq!(COUNT.get(), before + 1);
            assert!(core_args_want_full(&u, &[nested]));
            for &id in &ids { assert!(AotClass::of(&u, id) == AotClass::Full); }
            assert!(AotClass::of(&u, instance) == AotClass::Full);
            assert_eq!(COUNT.get(), before + 1);
        });
    }

    #[test]
    fn definition_levels_belong_to_one_program() {
        isolated_test!(definition_levels_belong_to_one_program);
        let (hot, a) = crate::jit::tests::unit_of("hot_owner", "#![no_std] #[relax(hot)] pub fn f() {}", &["f"], false);
        let (cold, b) = crate::jit::tests::unit_of("cold_owner", "#![no_std] pub fn f() {}", &["f"], false);
        owner::call(Class::Program, || {
            let FnKey::Inst(d, _) = *hot.fns[a[0] as usize].key() else { unreachable!() };
            assert!(matches!(*cold.fns[b[0] as usize].key(), FnKey::Inst(other, _) if d == other));
            assert!(is_marked(&hot, a[0]));
            assert!(!is_marked(&cold, b[0]));
            assert!(is_marked(&hot, a[0]));
        });
    }

    #[test]
    fn core_algorithms_follow_nested_arguments() {
        isolated_test!(core_algorithms_follow_nested_arguments);
        use crate::jit::cache_target::{MakepadOsTarget, TestCrate};
        use crate::types::{ClosureArgs, RegionArgsId};
        let dir = std::env::temp_dir().join(format!("relax-core-args-{}", std::process::id()));
        let lib = "#![no_std] pub struct Iter<T>(T); pub struct File; pub enum Strategy {}
            #[relax(hot)] pub fn algorithm<T>() {}
            #[relax(O2)] pub fn bounded<T>() {} pub fn unmarked<T>() {}";
        let app = "#![no_std] pub struct Cold; pub fn ordinary() {}
            #[relax(hot)] pub struct Marked;
            #[relax(hot)] pub mod hot { pub struct Data; pub fn compare() {} }
            #[relax(hot)] pub fn local<T>() {}";
        let graph = MakepadOsTarget::X86_64.test_crates(&dir, &[
            TestCrate { name: "core", text: lib, features: &[], deps: &[] },
            TestCrate { name: "app", text: app, features: &[], deps: &[0] },
        ], |_| {});
        std::fs::remove_dir_all(dir).unwrap();
        let u = &graph.unit;
        owner::call(Class::Program, || {
            let tys = &u.tcx.tys;
            let def = |name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
            let adt = |name, args: &[TyId]| tys.intern(TyKind::Adt(def(name), tys.mk_list(args), RegionArgsId::EMPTY));
            let item = |name| tys.intern(TyKind::FnDef(def(name), crate::types::List::EMPTY, RegionArgsId::EMPTY));
            let closure = |name, capture| tys.intern(TyKind::Closure(0, 1, ClosureArgs {
                parent_args: item(name), closure_kind_ty: tys.unit, closure_sig_as_fn_ptr_ty: tys.unit,
                tupled_upvars_ty: tys.intern(TyKind::Tuple(tys.mk_list(&[capture]))),
            }));
            let class = |name, ty| AotClass::of(u, u.fn_id(FnKey::Inst(def(name), vec![ty])));
            let cold = adt("Cold", &[]);
            let hot = adt("Data", &[]);
            let scalar = adt("Iter", &[tys.intern(TyKind::Slice(tys.u64_))]);
            let pair = tys.intern(TyKind::Tuple(tys.mk_list(&[tys.usize_, scalar])));
            assert!(core_args_want_full(u, &[pair]));
            assert!(core_args_want_full(u, &[adt("Strategy", &[]), pair]));
            assert!(!core_args_want_full(u, &[adt("File", &[]), pair]));
            assert!(!core_args_want_full(u, &[tys.mk_array(tys.u32_, tys.const_usize(3))]));
            assert!(core_args_want_full(u, &[tys.mk_array(hot, tys.const_usize(3))]));
            assert!(class("algorithm", scalar) == AotClass::Full);
            assert!(class("bounded", scalar) == AotClass::Bounded);
            assert!(class("local", cold) == AotClass::Full);
            assert!(class("unmarked", hot) == AotClass::Streaming);
            for ty in [cold, item("ordinary"), closure("ordinary", tys.u32_), closure("algorithm", cold)] {
                let nested = adt("Iter", &[ty]);
                assert!(!core_args_want_full(u, &[scalar, nested]));
                assert_eq!(is_marked(u, u.fn_id(FnKey::Inst(def("algorithm"), vec![nested]))), cfg!(feature = "makepados"));
            }
            for ty in [hot, adt("Marked", &[]), item("compare"), closure("compare", cold), closure("ordinary", hot)] {
                let nested = adt("Iter", &[ty]);
                assert!(core_args_want_full(u, &[cold, nested]));
                assert!(core_args_want_full(u, &[nested, cold]));
            }
        });
    }

    #[test]
    fn full_override_also_upgrades_unmarked_functions() {
        isolated_test!(full_override_also_upgrades_unmarked_functions);
        let (u, ids) = crate::jit::tests::unit_of_opt("aot_full", "#![no_std] pub fn plain() {}", &["plain"], false, &["+aot=full"]);
        owner::call(Class::Program, || {
            assert!(!is_marked(&u, ids[0]));
            assert!(is_full(&u, ids[0]));
        });
    }

    /// Whether each fn is marked. Its closures, if any, are as it is.
    fn marks(tag: &str, source: &str, fns: &[&str]) -> Vec<bool> {
        let (u, ids) = crate::jit::tests::unit_of(tag, source, fns, false);
        owner::call(Class::Program, || ids.iter().map(|&id| {
            let FnKey::Inst(def, _) = *u.fns[id as usize].key() else { unreachable!() };
            let marked = is_marked(&u, id);
            for e in crate::program::closure_exprs(&u.prog, def) {
                let file = u.prog.def(def).file;
                let closure = u.fn_id(FnKey::Closure(file, e, id));
                assert_eq!(is_marked(&u, closure), marked, "a closure of {}", u.fns[id as usize].name());
            }
            marked
        }).collect())
    }

    /// A mark covers what is written inside the item that carries it, and nothing beside it.
    #[test]
    fn a_mark_covers_its_fn_impl_module_and_crate() {
        isolated_test!(a_mark_covers_its_fn_impl_module_and_crate);
        let src = "#![no_std] #[relax(hot)] pub fn on_fn() { fn in_fn() {} in_fn(); (|| ())() } pub fn plain() { (|| ())() } pub struct S;
            #[relax(hot)] impl S { pub fn on_impl(&self) {} } impl S { pub fn beside(&self) {} }
            #[relax(hot)] pub mod outer { pub mod deep { pub struct T; impl T { pub fn method(&self) { (|| ())() } } } pub fn free() {} }
            pub mod inner { #![relax(hot)] pub fn by_inner() {} }
            #[cfg_attr(all(), relax(hot))] pub fn by_cfg() {} #[cfg_attr(any(), relax(hot))] pub fn cfg_off() {}";
        let fns = ["on_fn", "in_fn", "on_impl", "method", "free", "by_inner", "by_cfg", "plain", "beside", "cfg_off"];
        assert_eq!(marks("aot_marks", src, &fns), [true, true, true, true, true, true, true, false, false, false]);
        let src = "#![no_std] #![relax(hot)] pub fn root() {} pub mod m { pub struct T; impl T { pub fn method(&self) {} } }";
        assert_eq!(marks("aot_crate_mark", src, &["root", "method"]), [true, true]);
        let src = "#![no_std] #![cfg_attr(not(rustc), relax(hot))] pub fn root() {}";
        assert_eq!(marks("aot_crate_cfg_mark", src, &["root"]), [true]);
    }

    /// `call_once` of a marked closure or fn is marked as they are.
    #[test]
    fn a_shim_is_of_the_class_of_what_it_calls() {
        isolated_test!(a_shim_is_of_the_class_of_what_it_calls);
        use relax_types::instance::ShimKind;
        let src = "#![no_std] #[relax(hot)] pub fn hot() { (|| ())() } pub fn plain() { (|| ())() }";
        let (u, ids) = crate::jit::tests::unit_of("aot_shim_marks", src, &["hot", "plain"], false);
        owner::call(Class::Program, || {
            let [hot, plain] = [0, 1].map(|i| { let FnKey::Inst(d, _) = *u.fns[ids[i] as usize].key() else { unreachable!() }; d });
            for (def, marked) in [(hot, true), (plain, false)] {
                let item = u.tcx.tys.intern(TyKind::FnDef(def, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
                for kind in [ShimKind::ClosureOnce { call_once: plain, closure: def, track_caller: false }, ShimKind::FnPtr(plain, item), ShimKind::Reify(def, None)] {
                    assert_eq!(shim_level(&u, &ShimInstance { kind, args: Vec::new() }) >= 2, marked, "{kind:?}");
                }
            }
        });
    }

    /// A marked argument never changes the class of an unmarked generic body.
    #[test]
    fn an_instance_keeps_its_own_class() {
        isolated_test!(an_instance_keeps_its_own_class);
        let src = "#![no_std] pub struct Map<I, F>(I, F); pub fn run<T>() {} #[relax(hot)] pub fn hot() {} pub fn plain() {}";
        let (u, ids) = crate::jit::tests::unit_of("aot_closure_args", src, &["hot", "plain", "run"], false);
        owner::call(Class::Program, || {
            let [hot, plain, run] = [0, 1, 2].map(|i| { let FnKey::Inst(d, _) = *u.fns[ids[i] as usize].key() else { unreachable!() }; d });
            let map = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.def(d).kind == DefKind::Struct && u.prog.name(d) == "Map").unwrap();
            let (tys, none) = (&u.tcx.tys, crate::types::RegionArgsId::EMPTY);
            for def in [hot, plain] {
                let item = tys.intern(TyKind::FnDef(def, crate::types::List::EMPTY, none));
                let closure = tys.intern(TyKind::Closure(0, 1, crate::types::ClosureArgs { parent_args: item,
                    closure_kind_ty: tys.unit, closure_sig_as_fn_ptr_ty: tys.unit, tupled_upvars_ty: tys.unit }));
                for f in [item, closure] {
                    let adapter = tys.intern(TyKind::Adt(map, tys.mk_list(&[tys.u32_, f]), none));
                    let nested = tys.intern(TyKind::Adt(map, tys.mk_list(&[adapter, tys.u32_]), none));
                    for ty in [f, adapter, nested] { assert!(!is_marked(&u, u.fn_id(FnKey::Inst(run, vec![ty])))); }
                }
            }
            assert!(!is_marked(&u, u.fn_id(FnKey::Inst(run, vec![tys.u32_]))));
        });
    }

    /// A module mark covers its methods, without promoting generated glue.
    #[test]
    fn a_module_mark_excludes_glue() {
        isolated_test!(a_module_mark_excludes_glue);
        let src = "#![no_std] pub struct Holder<T>(T); #[relax(hot)] pub mod m { pub struct Hot(u8); } pub struct Plain(u8); pub fn f() {}";
        let (u, _) = crate::jit::tests::unit_of("aot_glue_marks", src, &["f"], false);
        owner::call(Class::Program, || {
            let (tys, none) = (&u.tcx.tys, crate::types::RegionArgsId::EMPTY);
            let adt = |name: &str, args: &[TyId]| {
                let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.def(d).kind == DefKind::Struct && u.prog.name(d) == name).unwrap();
                tys.intern(TyKind::Adt(d, tys.mk_list(args), none))
            };
            for ty in [adt("Hot", &[]), adt("Plain", &[])] {
                for ty in [ty, adt("Holder", &[ty]), tys.intern(TyKind::Slice(ty)), tys.intern(TyKind::Tuple(tys.mk_list(&[tys.u32_, ty])))] {
                    assert!(!is_marked(&u, u.fn_id(FnKey::Glue(GLUE_CLONE, ty))));
                }
            }
        });
    }

    /// The attribute is the crate `relax-attr`'s macro: its path marks as its name does, at any level.
    #[test]
    fn a_mark_may_be_written_by_its_path() {
        isolated_test!(a_mark_may_be_written_by_its_path);
        let src = "#![no_std] #[relax_attr::relax(hot)] pub fn by_path() {} #[::relax_attr::relax(hot)] pub fn by_root() {}
            #[relax_attr::relax(O2)] pub fn o2() {} #[relax_attr::relax(O3)] pub fn o3() {} #[inline] #[relax(hot)] pub fn by_name() {}
            pub struct S; #[relax_attr::relax(hot)] impl S { pub fn on_impl(&self) {} }
            #[relax_attr::relax(keep_reachable)] pub fn kept() {} #[inline] pub fn plain() {}";
        let fns = ["by_path", "by_root", "o2", "o3", "by_name", "on_impl", "kept", "plain"];
        assert_eq!(marks("aot_path_marks", src, &fns), [true, true, true, true, true, true, false, false]);
    }
}
