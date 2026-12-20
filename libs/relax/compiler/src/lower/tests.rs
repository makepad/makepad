//! The unit tests of lower.rs and its submodules (compiled under `cargo test` only).

use super::*;

#[test]
fn lower_flat_drop_scopes_match_nested_lifo_order() {
    isolated_test!(lower_flat_drop_scopes_match_nested_lifo_order);
    let source = r#"
use std::cell::Cell;
struct Mark<'a>(&'a Cell<u64>, u64);
impl Drop for Mark<'_> {
    fn drop(&mut self) { self.0.set(self.0.get() * 10 + self.1); }
}
pub fn trace(out: &mut u64) {
    fn inner(log: &Cell<u64>, early: bool) {
        let _outer = &Mark(log, 1);
        let _late;
        loop {
            let _inner = Mark(log, 3);
            _late = Mark(log, 2);
            let _held = &Mark(log, 4);
            if early { return }
            break;
        }
        let _after = Mark(log, 5);
    }
    let log = Cell::new(0);
    let run = |early| {
        let _closure_local = Mark(&log, 6);
        inner(&log, early);
    };
    run(false);
    run(true);
    *out = log.get();
}
"#;
    crate::reload_async_tests::live_app("lower_drop_order", &[("lib.rs", source)], &["trace"], |call, _| {
        // break drops 4,3 before creating 5. Return skips 5. Both exit the outer
        // scope (late-initialized local 2, extended temporary 1), then the closure (6).
        assert_eq!(call("trace"), 435216_43216);
    });
}

#[test]
fn lower_scratch_nested_checkouts_reset_local_state() {
    let mut outer = LcxScratch::take(2);
    outer.locals[0] = Some(LocalSt::Slot(VReg(7)));
    outer.foreign[1] = true;
    let mut inner = LcxScratch::take(2);
    assert!(inner.locals[0].is_none());
    inner.addr_taken[0] = true;
    inner.drop_flags[0] = Some(VReg(1));
    inner.decl_depth[0] = Some(3);
    let buffer = inner.locals.as_ptr();
    drop(inner);
    let next = LcxScratch::take(1);
    assert_eq!(next.locals.as_ptr(), buffer);
    assert!(!next.addr_taken[0] && next.drop_flags[0].is_none() && next.decl_depth[0].is_none());
    assert!(matches!(outer.locals[0], Some(LocalSt::Slot(VReg(7)))));
    assert!(outer.foreign[1]);
}

#[cfg(test)]
mod query_drop_tests {
    #[test]
    fn queries_during_thread_local_destruction() {
        isolated_test!(queries_during_thread_local_destruction);
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        struct OnDrop { input: Arc<(crate::program::Program, crate::tcx::Tcx)>, success: Arc<AtomicBool> }
        impl Drop for OnDrop {
            fn drop(&mut self) {
                let (prog, tcx) = &*self.input;
                let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    assert!(!tcx.needs_drop(prog, crate::tcx::TypingEnv::fully_monomorphized(&prog), tcx.tys.bool_));
                })).is_ok();
                self.success.store(ok, Ordering::Relaxed);
            }
        }
        thread_local! { static CLEANUP: std::cell::RefCell<Option<OnDrop>> = const { std::cell::RefCell::new(None) }; }
        let input = Arc::new((crate::program::Program::new(&Arc::new(crate::Session::default())), crate::tcx::Tcx::new()));
        let success = Arc::new(AtomicBool::new(false));
        let result = success.clone();
        std::thread::spawn(move || {
            CLEANUP.with(|slot| *slot.borrow_mut() = Some(OnDrop { input: input.clone(), success }));
            let (prog, tcx) = &*input;
            assert!(!tcx.needs_drop(prog, crate::tcx::TypingEnv::fully_monomorphized(&prog), tcx.tys.bool_));
        }).join().unwrap();
        assert!(result.load(Ordering::Relaxed), "query must remain callable from a TLS destructor");
    }
}

#[cfg(test)]
mod illegal_move_tests {
    /// Moves rustc's borrowck rejects (E0507, E0508, E0509), run before any borrow check answers
    /// (`makepad test` checks a dependency beside its tests): each would leave two owners of one
    /// value, a double free when both drop. The lowering refuses the body instead; valid moves of
    /// the same shapes still run.
    const SRC: &str = r#"
pub struct WithDrop { pub name: String }
impl Drop for WithDrop { fn drop(&mut self) {} }
pub struct Pair { pub a: String, pub b: String }
fn call_fn<F: Fn() -> usize>(f: F) -> usize { f() + f() }
fn s(x: &str) -> String { x.to_string() }
// fab_arms' planner: the inner `move` closure takes `model` out of the FnMut flat_map closure
pub fn fnmut_capture(out: &mut usize) { let model = vec![s("arm")]; *out = (0..3).flat_map(|i| (0..2).map(move |k| model.len() + i + k)).count(); }
pub fn fn_capture(out: &mut usize) { let x = s("once"); *out = call_fn(move || { let t = x; t.len() }); }
pub fn deref_ref(out: &mut usize) { let r = &s("ab"); let v: String = *r; *out = v.len(); }
pub fn field_through_ref(out: &mut usize) { let p = &Pair { a: s("a"), b: s("b") }; let v = p.a; *out = v.len(); }
pub fn rc_deref(out: &mut usize) { let r = std::rc::Rc::new(s("abc")); let v: String = *r; *out = v.len(); }
pub fn vec_index(out: &mut usize) { let v = vec![s("a")]; let x = v[0]; *out = x.len(); }
pub fn array_index(out: &mut usize) { let a = [s("a"), s("bb")]; let x = a[1]; *out = x.len(); }
pub fn slice_index(out: &mut usize) { let a: &[String] = &[s("a")]; let x = a[0]; *out = x.len(); }
pub fn drop_type_field(out: &mut usize) { let w = WithDrop { name: s("abcd") }; let x = w.name; *out = x.len(); }
pub fn ref_pattern(out: &mut usize) { let r = &Some(s("ab")); *out = match r { &Some(x) => x.len(), &None => 0 }; }
pub fn borrowed_scrutinee(out: &mut usize) { let r = &Some(s("abc")); *out = match *r { Some(x) => x.len(), None => 0 }; }
pub fn let_pattern_index(out: &mut usize) { let v = vec![(s("a"), 1)]; let (x, _) = v[0]; *out = x.len(); }
pub enum Shape { Circle(u32, String), Dot }
// valid: an owned local's field, a Box's contents, a temporary's field, a closure param's capture
pub fn valid_moves(out: &mut usize) {
    let p = Pair { a: s("a"), b: s("bb") };
    let a = p.a;
    let b = Box::new(s("ccc"));
    let c = *b;
    let d = (s("dddd"), 1).0;
    let e: usize = vec![s("e")].into_iter().flat_map(|x| (0..2).map(move |k| x.len() + k)).sum();
    let f = match Some(s("ff")) { Some(x) => x.len(), None => 0 };
    // a pattern binding only Copy parts of a borrowed or indexed place reads it, moves nothing
    let shapes = vec![Shape::Circle(3, s("c")), Shape::Dot];
    let Shape::Circle(r, _) = shapes[0] else { return };
    let r2 = &shapes;
    let Shape::Circle(q, ref name) = r2[0] else { return };
    *out = a.len() + p.b.len() * 10 + c.len() * 100 + d.len() * 1000 + e * 10000 + f * 100000 + (r + q) as usize * 1000000 + name.len() * 10000000;
}
"#;

    #[test]
    fn moves_rustc_rejects_are_refused_at_lowering() {
        isolated_test!(moves_rustc_rejects_are_refused_at_lowering);
        crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let dir = std::env::temp_dir().join(format!("relax-illegal-moves-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, SRC).unwrap();
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "illegal_moves", false).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = crate::jit::Unit::new(prog, tcx, core);
        let up = &mut *u as *mut crate::jit::Unit;
        let run = |name: &str| -> Result<usize, String> {
            let def = (0..u.prog.defs.len()).map(|i| crate::program::DefId(i as u32)).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name).unwrap();
            let entry = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(crate::jit::FnKey::Inst(def, vec![])); u.entry(f) });
            let mut out = 0usize;
            unsafe { crate::jit::call_jit(up, entry, &mut out as *mut usize as u64) }.map(|_| out).map_err(|p| p.message)
        };
        let cases = [
            ("fnmut_capture", "cannot move out of `model`, a captured variable in an `FnMut` closure (E0507)"),
            ("fn_capture", "cannot move out of `x`, a captured variable in an `Fn` closure (E0507)"),
            ("deref_ref", "cannot move out of a value which is behind a shared reference (E0507)"),
            ("field_through_ref", "cannot move out of a field of `&Pair`, which is behind a reference (E0507)"),
            ("rc_deref", "cannot move out of dereference of `Rc<String>` (E0507)"),
            ("vec_index", "cannot move out of index of `Vec<String>` (E0507)"),
            ("array_index", "cannot move out of type `[String; 2]`, a non-copy array (E0508)"),
            ("slice_index", "cannot move out of type `[String]`, a non-copy slice (E0508)"),
            ("drop_type_field", "cannot move out of type `WithDrop`, which implements the `Drop` trait (E0509)"),
            ("ref_pattern", "in a `&` pattern (E0507)"),
            ("borrowed_scrutinee", "cannot move out of a value which is behind a shared reference (E0507)"),
            ("let_pattern_index", "cannot move out of index of `Vec<(String, i32)>` (E0507)"),
        ];
        let mut wrong = Vec::new();
        for (name, msg) in cases {
            match run(name) {
                Err(e) if e.contains("compile error in ") && e.contains(msg) => {}
                other => wrong.push(format!("{name}: {other:?}")),
            }
        }
        assert!(wrong.is_empty(), "not refused as rustc does:\n{}", wrong.join("\n"));
        assert_eq!(run("valid_moves"), Ok(16_234_321));
    }
}

#[cfg(test)]
mod coro_overlap_tests {
    use super::*;

    #[test]
    fn await_slot_overlap_is_rejected() {
        let word = Mem::Int(8, false);
        for copy_before_drop in [true, false] {
            let mut f = Func::new("await_slot_overlap".into(), 0);
            let env = f.vreg(Cls::I);
            let cx = f.vreg(Cls::I);
            f.params.extend([env, cx]);
            // The second variant holds the Ready payload and a smaller awaited future.
            let first_size = 16;
            let first_slot = f.slot(first_size, 8);
            let kept_slot = f.slot(8, 8);
            let next_slot = f.slot(8, 8);
            let first = f.vreg(Cls::I);
            let kept = f.vreg(Cls::I);
            let next = f.vreg(Cls::I);
            let value = f.vreg(Cls::I);
            let entry = f.block();
            let head = f.block();
            let pending = f.block();
            let ready = f.block();
            let head2 = f.block();
            let pending2 = f.block();
            let ready2 = f.block();
            let exit = f.block();

            f.blocks[entry as usize].insts.extend([Inst::SlotAddr(first, first_slot), Inst::Copy(first, env, first_size)]);
            f.blocks[entry as usize].term = Term::Jump(head);
            for (poll, fut, ok, pend) in [(head, first, ready, pending), (head2, next, ready2, pending2)] {
                f.blocks[poll as usize].insts.push(Inst::Load(word, value, fut, 0));
                f.blocks[poll as usize].term = Term::Branch(value, ok, pend);
                f.blocks[pend as usize].term = Term::Ret(vec![]);
            }
            let b = &mut f.blocks[ready as usize];
            b.insts.push(Inst::SlotAddr(kept, kept_slot));
            let copy = Inst::Copy(kept, env, 8);
            if copy_before_drop { b.insts.push(copy.clone()); }
            b.insts.push(Inst::Call(Callee::Fn(0), vec![first], vec![]));
            b.insts.push(Inst::StorageDead(first_slot));
            let dead_inst = b.insts.len();
            if !copy_before_drop { b.insts.push(copy); }
            b.insts.push(Inst::SlotAddr(next, next_slot));
            let next_init = b.insts.len();
            b.insts.push(Inst::Copy(next, env, 8));
            b.term = Term::Jump(head2);
            f.blocks[ready2 as usize].insts.extend([
                Inst::Call(Callee::Fn(1), vec![next], vec![]),
                Inst::Load(word, value, kept, 0),
            ]);
            f.blocks[ready2 as usize].term = Term::Jump(exit);
            f.blocks[exit as usize].term = Term::Ret(vec![]);

            let c = Coro {
                ct: TyId(0), env, cx, frame_off: 16, tag: word, up_size: 24,
                await_slots: vec![
                    AwaitSpan { slot: first, point: 0, init_blk: entry, init_inst: 1, ok_blk: ready, dead_blk: ready, dead_inst },
                    AwaitSpan { slot: next, point: 1, init_blk: ready, init_inst: next_init, ok_blk: ready2, dead_blk: ready2, dead_inst: 1 },
                ],
                await_tys: vec![], poll_scratch: vec![], call_private: Default::default(), call_sret: Default::default(),
                poll_ret: TyId(0), suspends: vec![(pending, head, exit), (pending2, head2, exit)],
                cancel_end: Some(exit), pending_ret: exit, after_done: exit, after_panic: exit,
            };
            let result = coroutine_transform(&mut f, &c, 8, &Default::default(), &Default::default());
            if copy_before_drop {
                let err = result.expect_err("the payload copy overlaps the live first future");
                assert!(err.contains("coroutine await slot"), "{err}");
            } else {
                let (size, _, _, _) = result.expect("the payload copy follows the drop");
                assert_eq!(size, c.up_size + first_size, "both variants fit in the first future's bytes");
                for addr in [first, kept] {
                    assert!(f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i,
                        Inst::IBinI(IOp::Add, U64, d, base, off) if *d == addr && *base == env && *off == i64::from(c.up_size)
                    )), "slot address {addr:?} must reuse the start of the variant");
                }
            }
        }
    }
}

#[cfg(test)]
mod fold_soundness_tests {
    use super::*;

    /// RIR registers are not SSA: a register a loop assigns again is not a constant, however
    /// constant its first definition looks (`rir_writes` counts every block, the parameters).
    #[test]
    fn a_register_assigned_in_a_loop_is_written_more_than_once() {
        let mut f = Func::new("t".to_string(), 0);
        let x = f.vreg(Cls::I);
        let y = f.vreg(Cls::I);
        let c = f.vreg(Cls::I);
        let entry = f.block();
        let head = f.block();
        let body = f.block();
        f.blocks[entry as usize].insts.push(Inst::Iconst(x, 0));
        f.blocks[entry as usize].term = Term::Jump(head);
        f.blocks[head as usize].insts.push(Inst::ICmpI(Cond::Ne, false, c, x, 0));
        f.blocks[head as usize].term = Term::Branch(c, body, entry);
        f.blocks[body as usize].insts.push(Inst::Iconst(y, 1));
        f.blocks[body as usize].insts.push(Inst::Mov(x, y));
        assert_eq!(rir_writes(&f, &[], x), 2, "x: Iconst in the entry block, Mov in the loop");
        assert_eq!(rir_writes(&f, &[], y), 1);
        assert_eq!(rir_writes(&f, &[], c), 1);
        f.params.push(y);
        assert_eq!(rir_writes(&f, &[], y), 2, "a parameter is a definition");
        let entry_inits = [Inst::Iconst(c, 1)];
        assert_eq!(rir_writes(&f, &entry_inits, c), 2, "the entry initialisations count");
    }
}

#[cfg(test)]
mod item_hint_tests {
    use crate::hints::RelaxHints;

    /// Set in the child that loads the program, to its package folder.
    const CHILD: &str = "RELAX_ITEM_HINTS_PACKAGE";

    /// Each fn's name says nothing; what it must arrive with is the table below.
    const APP: &str = r#"
use relax_api as relax;
use relax_api::cold_stub;
use relax_api::pure as constant;

#[relax_api::devirt]
pub fn free(x: u32) -> u32 { x }
#[relax::simd(fast)]
pub fn aliased(x: u32) -> u32 { x }
#[relax_api::hint::no_alias]
pub fn through_hint(x: u32) -> u32 { x }
#[relax_api::relax_hint(devirt, simd(fast), specialize(0, 2))]
pub fn listed(a: u32, b: u32, c: u32) -> u32 { a + b + c }
#[cold_stub]
pub fn imported(x: u32) -> u32 { x }
#[constant]
pub fn renamed(x: u32) -> u32 { x }
#[relax_api::pure]
#[cfg_attr(all(), relax_api::escape_free, inline(never))]
#[relax::specialize(0)]
pub fn stacked(x: u32) -> u32 { x }
pub fn unhinted(x: u32) -> u32 { x }

#[relax_api::devirt]
pub fn with_inner(x: u32) -> u32 {
    fn inner(x: u32) -> u32 { x }
    #[relax_api::hot_loop]
    fn hinted_inner(x: u32) -> u32 { x }
    inner(hinted_inner(free(x)))
}

pub struct S;
pub type SelfOfS = S;
#[relax_api::relax_hint(simd(fast), devirt, pure, cold_stub, hot_loop, runtime_const, specialize(1))]
impl S {
    pub fn inherits(&self, x: u32) -> u32 { x }
    #[relax_api::no_alias]
    #[relax_api::specialize(1)]
    pub fn adds(&self, x: u32) -> u32 { x }
}
impl S {
    #[relax_api::escape_free]
    pub fn method(&self) -> u32 { 1 }
    pub fn plain_method(&self) -> u32 { 2 }
}

pub trait Shape {
    #[relax_api::devirt]
    fn default_method(&self) -> u32 { 3 }
}
impl Shape for S {}

#[relax_api::escape_free]
pub mod outer {
    #[relax_api::no_alias]
    pub mod middle {
        pub fn nested(x: u32) -> u32 {
            fn deep(x: u32) -> u32 { x }
            deep(x)
        }
        pub struct T;
        #[relax_api::simd_fast]
        impl T {
            pub fn all_levels() {}
        }
    }
    macro_rules! make { ($name:ident) => { #[relax_api::pure] pub fn $name() {} } }
    make!(made);
}
"#;

    #[test]
    fn hint_attributes_reach_each_fns_rir_when_parsed_and_when_restored() {
        let Some(dir) = std::env::var_os(CHILD) else { return spawn_cold_and_warm() };
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        std::env::set_current_dir(dir).unwrap();
        crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
        let session = std::sync::Arc::new(crate::session_from_env(&[]).unwrap());
        let mut loaded = crate::run::load_check_session(&session, &["hint_app".to_string()]).unwrap();
        let krate = (0..loaded.unit.prog.crates.len() as u32)
            .find(|&k| loaded.unit.prog.syms.str(loaded.unit.prog.crates[k as usize].name) == "hint_lib")
            .expect("hint_lib crate");
        // the check takes the attributes it left on the items: no "cannot find attribute", no error
        let mut own = vec![false; loaded.unit.prog.crates.len()];
        own[krate as usize] = true;
        let mut errors: Vec<String> = loaded.front.values().chain(loaded.items.values()).flatten()
            .filter(|d| d.severity == crate::diag::Severity::Error || d.message.contains("attribute"))
            .map(|d| format!("{}:{}: {}", d.file, d.line, d.message)).collect();
        errors.extend(crate::check::own_errors(&loaded.unit.prog, krate, &loaded.unit.prog.errors, "resolve"));
        errors.extend(crate::check::own_errors(&loaded.unit.prog, krate, &loaded.unit.tcx.errors, "typeck"));
        errors.extend(loaded.unit.prog.attribute_errors(crate::program::Judged::crates(&own)));
        assert!(errors.is_empty(), "{errors:#?}");
        let up = &mut *loaded.unit as *mut crate::jit::Unit;
        let u = &mut *loaded.unit;

        const NONE: RelaxHints = RelaxHints::NONE;
        let (devirt, fast, no_alias, escape) = (RelaxHints::DEVIRT, RelaxHints::SIMD_FAST, RelaxHints::NO_ALIAS, RelaxHints::ESCAPE_FREE);
        let params = |indices: &str| RelaxHints::parse_attr(&["specialize"], indices).unwrap();
        let want = [
            ("free", devirt),
            ("aliased", fast),
            ("through_hint", no_alias),
            ("listed", devirt.union(fast).union(params("0, 2"))),
            ("imported", RelaxHints::COLD_STUB),
            ("renamed", RelaxHints::PURE),
            ("stacked", RelaxHints::PURE.union(escape).union(params("0"))),
            ("unhinted", NONE),
            // a fn inside a fn takes nothing from it
            ("with_inner", devirt),
            ("inner", NONE),
            ("hinted_inner", RelaxHints::HOT_LOOP),
            // an impl passes down these two of its hints, and no parameter index
            ("inherits", fast.union(devirt)),
            ("adds", fast.union(devirt).union(no_alias).union(params("1"))),
            ("method", escape),
            ("plain_method", NONE),
            ("default_method", devirt),
            ("nested", escape.union(no_alias)),
            ("deep", escape.union(no_alias)),
            ("all_levels", fast.union(escape).union(no_alias)),
            ("made", RelaxHints::PURE.union(escape)),
        ];
        for (name, want) in want {
            let mut found = (0..u.prog.defs.len()).map(|i| crate::program::DefId(i as u32)).filter(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name);
            let def = found.next().unwrap_or_else(|| panic!("no fn `{name}`"));
            assert!(found.next().is_none(), "two fns are named `{name}`");
            let rir = crate::owner::call(crate::owner::Class::Program, || {
                // a trait's default method is compiled for a type: `S`'s
                let parent = u.prog.def(def).parent;
                let args = if u.prog.def(parent).kind == crate::program::DefKind::Trait {
                    let s = (0..u.prog.defs.len()).map(|i| crate::program::DefId(i as u32)).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == "SelfOfS").expect("the alias of S");
                    vec![u.tcx.type_of(&u.prog, s).expect("the type of S")]
                } else {
                    vec![]
                };
                let id = u.fn_id(crate::jit::FnKey::Inst(def, args));
                unsafe { crate::jit::source_rir(up, id) }
            });
            let rir = rir.unwrap_or_else(|e| panic!("`{name}` does not lower: {e}"));
            assert_eq!(rir.hints, want, "the hints of `{name}`: got `{}`, want `{want}`", rir.hints);
        }
        crate::cache::Cache::flush_front_graphs().unwrap();
    }

    /// Loads one package twice in child processes over one cache: parsed, then restored from it.
    fn spawn_cold_and_warm() {
        let dir = std::env::temp_dir().join(format!("relax-item-hints-{}", std::process::id()));
        // (an earlier failed run's cache would make the first load a restore)
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("libs/hint_lib")).unwrap();
        std::fs::create_dir_all(dir.join("app")).unwrap();
        let api = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../relax_api");
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"libs/hint_lib\", \"app\"]\nresolver = \"2\"\n").unwrap();
        let lib_manifest = format!("[package]\nname = \"hint_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[package.metadata.relax]\napp-scope = false\n[dependencies]\nrelax-api = {{ path = '{}' }}\n", api.display());
        std::fs::write(dir.join("libs/hint_lib/Cargo.toml"), lib_manifest).unwrap();
        std::fs::write(dir.join("libs/hint_lib/lib.rs"), APP).unwrap();
        std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"hint_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\nhint_lib = { path = \"../libs/hint_lib\" }\n").unwrap();
        std::fs::write(dir.join("app/lib.rs"), "pub fn entry() -> u32 { hint_lib::free(0) }\n").unwrap();
        for step in ["parsed", "restored"] {
            let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lower::tests::item_hint_tests::hint_attributes_reach_each_fns_rir_when_parsed_and_when_restored", "--nocapture", "--test-threads=1"])
                .env(CHILD, &dir).env("RELAX_CACHE", "on").env("RELAX_CACHE_DIR", dir.join("cache")).env("RELAX_BOOT_TRACE", "1")
                .env_remove("RELAX_WORKSPACE").env_remove("RELAX_LINT_FLAGS"));
            let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && stdout.contains("1 passed"), "{step}: the child failed\n{stdout}\n{stderr}");
            // the dependency crate: parsed and recorded first, then read back from its crate image
            // (the checked root `hint_app` reloads on every `load_check_session` for lint uses)
            let trace: Vec<&str> = stderr.lines().filter(|l| l.contains("hint_lib") || l.contains("hint_app") || l.contains("restored")).collect();
            let recorded = stderr.contains("hint_lib: crate record written");
            let restored = stderr.contains("hint_lib: no crate record: loaded from an image");
            assert_eq!((recorded, restored), (step == "parsed", step == "restored"), "{step}: (recorded, restored) of\n{}", trace.join("\n"));
            assert!(stderr.contains("hint_app: crate record written"), "{step}: checked root must re-parse for lint uses\n{}", trace.join("\n"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A #[track_caller] site's Location reached through two spellings of one file (a module another
/// crate declares with `#[path]`, as makepad-agents declares the terminal's `term`) is one object.
/// The pool names it `loc:<file>:<line>:<col>` and identifies named data by that name alone: a
/// second object of the name failed `makepad precompile` as conflicting storage.
#[test]
fn location_is_one_object_per_shown_file() {
    isolated_test!(location_is_one_object_per_shown_file);
    let (u, _) = crate::jit::tests::unit_of("location_spellings", r#"#![no_std]
        #[lang = "panic_location"] pub struct Location<'a> { file: &'a str, line: u32, col: u32 }
        pub fn main() {}
    "#, &["main"], false);
    let root = crate::dirs::workspace_dir();
    let direct = format!("{root}/apps/terminal/src/term/color.rs");
    let via_path = format!("{root}/tools/agents/src/../../../apps/terminal/src/term/color.rs");
    let shown = crate::builtins::file_macro_path(&direct);
    assert_eq!(crate::builtins::file_macro_path(&via_path), shown, "file!() names one file");
    crate::owner::call(crate::owner::Class::Program, || {
        let at = location_const(&u, &direct, 60, 19);
        assert_eq!(location_const(&u, &via_path, 60, 19), at, "both spellings share the object");
        let Some(&crate::syms::SymKind::Data(i)) = u.syms.kind_ref(at.id) else { panic!("{at:?} is no data object") };
        assert_eq!(u.syms.obj_name(i), Some(format!("loc:{shown}:60:19")));
        assert_ne!(location_const(&u, &direct, 61, 19), at, "another line is another object");
    });
}
