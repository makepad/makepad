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
fn lower_reused_scratch_keeps_promoted_data_and_callee_reads() {
    isolated_test!(lower_reused_scratch_keeps_promoted_data_and_callee_reads);
    use crate::gate::{self, CodeDigest, Dg};
    use crate::cache::pool_cert::{ReadKind, Subject};

    crate::borrowck::lazy::disable_gandalf();
    let (mut u, slots) = crate::jit::tests::unit_of_session("lower_borrow_reads", r#"
        #![no_std]
        pub fn read(_a: &[u32; 2], b: &u32) -> u32 { *b }
        pub fn caller() -> u32 { read(&[1, 2], &3) }
    "#, &["caller", "read"], crate::Session::default());
    u.cache_target_only = true;
    crate::owner::call(crate::owner::Class::Program, || {
        let slot = slots[0];
        let FnKey::Inst(def, _) = *u.fns[slot as usize].key() else { unreachable!() };
        let b = crate::typeck::codegen_body(&u.prog, &u.tcx, def, &[]);
        assert!(b.errors.is_empty(), "{:?}", b.errors);
        let lower = || {
            let mut cx = Lcx::new(&u, &b, "caller".into(), slot);
            assert!(scratch_is_fresh(&cx.scratch));
            assert!(!cx.missing_literal_borrows());
            let ty = b.ret;
            let l = cx.layout(ty);
            assert!(std::ptr::eq(cx.scratch.layouts[&ty], l));
            assert!(std::ptr::eq(cx.layout(ty), l));
            cx.lower_fn_body(def);
            cx.finish();
            assert!(cx.errors.is_empty(), "{:?}", cx.errors);
            cx.f.verify().unwrap();
            assert!(cx.scratch.entry_inits.is_empty() && cx.scratch.pad_cache.is_empty());
            assert!(!cx.f.blocks.iter().any(|b| matches!(b.term, Term::Invoke(..))));
            let body = gate::take(&cx.f);
            assert!(body.slots.contains(&slots[1]));
            assert_eq!(body.syms.len(), 2);
            let d = CodeDigest { own: Dg::Taken(body.clone()), ctx: Box::new([]) };
            let mut reads = Vec::new();
            gate::cert_inputs(&d, |dg| gate::Resolver::new(&u, &mut gate::Session).resolve(dg),
                |_| None, |kind, value| reads.push((kind, value)));
            assert!(matches!(reads.as_slice(), [(ReadKind::OwnLowering, Some((Subject::SelfRef, _, _)))]));
            (body, reads)
        };
        assert_eq!(lower(), lower());
    });
}

#[test]
fn lower_borrow_requests_are_scoped_to_the_current_body() {
    isolated_test!(lower_borrow_requests_are_scoped_to_the_current_body);
    crate::borrowck::lazy::disable_gandalf();
    let (u, ids) = crate::jit::tests::unit_of("lower_borrow_sites", r#"
        #![no_std]
        pub fn outer(x: u32) -> &'static [u32; 2] {
            let _nested = || &3u32;
            let _inline = const { &4u32 };
            let _local = &x;
            let _temporary = &[x, 5u32];
            let _mutable = &mut 6u32;
            &[1, 2]
        }
    "#, &["outer"], false);
    crate::owner::call(crate::owner::Class::Program, || {
        let parent = ids[0];
        let FnKey::Inst(def, _) = *u.fns[parent as usize].key() else { unreachable!() };
        let b = crate::typeck::codegen_body(&u.prog, &u.tcx, def, &[]);
        assert!(b.errors.is_empty(), "{:?}", b.errors);
        let closure = u.fn_id(FnKey::Closure(b.file, b.closures[0], parent));
        let sites = |id| {
            let mut cx = Lcx::new(&u, &b, "outer".into(), id);
            let mut out = Vec::new();
            if cx.scan_addr_taken() {
                cx.each_borrowed_literal(&mut |x| out.push(cx.ast().expr(x).kind()));
            }
            out
        };
        assert!(matches!(sites(parent).as_slice(), [ExprKind::Array(_)]));
        assert!(matches!(sites(closure).as_slice(), [ExprKind::Lit(_)]));
    });
}

#[test]
fn lower_address_scan_preserves_implicit_borrows_and_literal_requests() {
    isolated_test!(lower_address_scan_preserves_implicit_borrows_and_literal_requests);
    crate::borrowck::lazy::disable_gandalf();
    let (u, ids) = crate::jit::tests::unit_of("lower_address_roots", r#"
        #![no_std]
        pub fn implicit(pair: (u32, u32), mut captured: u32, owned: u32) -> u32 {
            let _borrow = || { captured = 1; };
            let _move = move || owned;
            match pair.0 { ref value => *value }
        }
        pub fn literal(_unused: u32) -> &'static u32 { &11u32 }
    "#, &["implicit", "literal"], false);
    crate::owner::call(crate::owner::Class::Program, || {
        for &slot in &ids {
            let FnKey::Inst(def, _) = *u.fns[slot as usize].key() else { unreachable!() };
            let b = crate::typeck::codegen_body(&u.prog, &u.tcx, def, &[]);
            assert!(b.errors.is_empty(), "{:?}", b.errors);
            let mut cx = Lcx::new(&u, &b, "address".into(), slot);
            let literal = cx.scan_addr_taken();
            if slot == ids[0] {
                assert!(!literal);
                let addressed = |name: &str| {
                    let i = b.locals.iter().position(|l| u.prog.syms.str(l.name) == name).unwrap();
                    cx.scratch.addr_taken[i]
                };
                assert!(addressed("pair") && addressed("captured") && !addressed("owned"));
            } else {
                assert!(b.res.is_empty() && literal && !cx.scratch.addr_taken[0]);
                let mut count = 0;
                cx.each_borrowed_literal(&mut |_| count += 1);
                assert_eq!(count, 1);
            }
        }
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

/// Every growing table of `s` holds nothing (scope_marks: the body's outermost scope).
fn scratch_is_fresh(s: &LcxScratch) -> bool {
    s.layouts.is_empty() && s.drop_types.is_empty() && s.trait_methods.is_empty() && s.pad_cache.is_empty()
        && s.guard_flags.is_empty() && s.loops.is_empty() && s.scope_locals.is_empty() && s.scope_temps.is_empty()
        && s.scope_temp_pos.is_empty() && s.stmt_temps.is_empty() && s.entry_inits.is_empty() && s.sd.is_empty()
        && matches!(s.scope_marks[..], [ScopeMark { locals: 0, temps: 0, stmt: 0, sd: 0, tail: None }])
}

fn fill_scratch(s: &mut LcxScratch, n: u32) {
    let layout: &'static Layout = Box::leak(Box::new(Layout { size: 1, align: 1, fields: vec![], tag: None,
        enc: crate::layout::TagEnc::Direct, variant_fields: vec![], leaves: None, niche: None, uninhabited: false }));
    for i in 0..n {
        let (r, t) = (VReg(i), TyId(i));
        s.layouts.insert(t, layout);
        s.drop_types.insert(t, true);
        s.pad_cache.insert(vec![i as u64], i);
        s.guard_flags.push(i);
        s.loops.push(LoopCx { label: None, brk: i, cont: i, result: None, scope_depth: 1, temps_depth: 1 });
        s.scope_locals.push(i);
        s.scope_temps.push((r, t, None));
        s.scope_temp_pos.push(1);
        s.scope_marks.push(ScopeMark { locals: 1, temps: 1, stmt: 1, sd: 1, tail: Some(1) });
        s.stmt_temps.push((r, t, Some(r)));
        s.entry_inits.push(Inst::Iconst(r, 0));
        s.sd.push((i, r, None));
    }
}

#[test]
fn lower_scratch_is_clean_after_a_body_and_after_an_unwind() {
    let mut first = LcxScratch::take(1);
    fill_scratch(&mut first, 40);
    drop(first);
    // The second body fits what the first one grew: its tables come back in place.
    let mut second = LcxScratch::take(1);
    assert!(scratch_is_fresh(&second));
    fill_scratch(&mut second, 40);
    let (temps, layouts) = (second.stmt_temps.as_ptr(), second.layouts.capacity());
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        second.locals[0] = Some(LocalSt::Slot(VReg(3)));
        std::panic::resume_unwind(Box::new(second.stmt_temps.len()));
    }));
    assert_eq!(*unwound.unwrap_err().downcast::<usize>().unwrap(), 40);
    let mut third = LcxScratch::take(1);
    assert!(scratch_is_fresh(&third) && third.locals[0].is_none());
    assert_eq!((third.stmt_temps.as_ptr(), third.layouts.capacity()), (temps, layouts));
    // A giant body leaves tables of bounded size.
    fill_scratch(&mut third, 5000);
    drop(third);
    let fourth = LcxScratch::take(1);
    assert!(scratch_is_fresh(&fourth));
    assert!(fourth.stmt_temps.capacity() < 1000 && fourth.layouts.capacity() < 1000 && fourth.pad_cache.capacity() < 1000);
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
pub struct BoxDrop { pub name: Box<String> }
impl Drop for BoxDrop { fn drop(&mut self) {} }
fn box_drop() -> BoxDrop { BoxDrop { name: Box::new(s("abcd")) } }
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
pub fn drop_type_box(out: &mut usize) { let x = *box_drop().name; *out = x.len(); }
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
            ("drop_type_box", "cannot move out of type `BoxDrop`, which implements the `Drop` trait (E0509)"),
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
            f.set_params([env, cx]);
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

            f.blocks.at_mut(entry as usize).extend([Inst::SlotAddr(first, first_slot), Inst::Copy(first, env, first_size)], 0);
            f.blocks[entry as usize].term = Term::Jump(head);
            for (poll, fut, ok, pend) in [(head, first, ready, pending), (head2, next, ready2, pending2)] {
                f.blocks.at_mut(poll as usize).push(Inst::Load(word, value, fut, 0), 0);
                f.blocks[poll as usize].term = Term::Branch(value, ok, pend);
                f.blocks[pend as usize].term = Term::Ret0;
            }
            let mut b = f.blocks.at_mut(ready as usize);
            b.push(Inst::SlotAddr(kept, kept_slot), 0);
            let copy = Inst::Copy(kept, env, 8);
            if copy_before_drop { b.push(copy.clone(), 0); }
            b.push(f.ops.call(Callee::Fn(0), [first], []), 0);
            b.push(Inst::StorageDead(first_slot), 0);
            let dead_inst = b.insts().len();
            if !copy_before_drop { b.push(copy, 0); }
            b.push(Inst::SlotAddr(next, next_slot), 0);
            let next_init = b.insts().len();
            b.push(Inst::Copy(next, env, 8), 0);
            b.term = Term::Jump(head2);
            let call = f.ops.call(Callee::Fn(1), [next], []);
            f.blocks.at_mut(ready2 as usize).extend([
                call,
                Inst::Load(word, value, kept, 0),
            ], 0);
            f.blocks[ready2 as usize].term = Term::Jump(exit);
            f.blocks[exit as usize].term = Term::Ret0;

            let c = Coro {
                ct: TyId(0), env, cx, frame_off: 16, tag: word, up_size: 24,
                await_slots: vec![
                    AwaitSpan { slot: first, point: 0, init_blk: entry, init_inst: 1, ok_blk: ready, dead_blk: ready, dead_inst },
                    AwaitSpan { slot: next, point: 1, init_blk: ready, init_inst: next_init, ok_blk: ready2, dead_blk: ready2, dead_inst: 1 },
                ],
                poll_scratch: vec![], call_private: Default::default(), call_sret: Default::default(),
                poll_ret: TyId(0), suspends: vec![(pending, head, exit), (pending2, head2, exit)], await_at: vec![], flags: vec![], origin: Default::default(),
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
                    assert!(f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i,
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

    #[test]
    fn vec_buffer_null_test_folds_but_raw_pointer_tests_survive() {
        isolated_test!(vec_buffer_null_test_folds_but_raw_pointer_tests_survive);
        let src = r#"
            #[inline(never)]
            pub fn checks(v: &Vec<*mut u8>, raw: &*const u8) -> u64 {
                v.as_ptr().is_null() as u64 | (v[0].is_null() as u64) << 1 | (raw.is_null() as u64) << 2
            }
            pub fn count(v: &Vec<u8>) -> usize {
                let mut n = v.len() + v.capacity();
                for x in v { n += *x as usize; }
                n
            }
            pub fn run(out: &mut u64) {
                let mut v = Vec::new();
                v.push(std::ptr::null_mut());
                *out = checks(&v, &std::ptr::null()) + count(&Vec::new()) as u64;
            }
        "#;
        crate::reload_async_tests::live_app("vec_buffer", &[("lib.rs", src)], &["run"], |call, _| {
            assert_eq!(call("run"), 6);
            let up = crate::reload_async_tests::LIVE_UNIT.load(std::sync::atomic::Ordering::Relaxed) as *mut Unit;
            let lower = |name: &str| crate::owner::call(crate::owner::Class::Program, || {
                // SAFETY: live_app keeps the unit alive and the owner has exclusive access.
                let u = unsafe { &mut *up };
                let id = (0..u.fns.len()).find(|&i| u.fns[i].name() == name).unwrap();
                // SAFETY: u is the live unit, and id is a slot of it.
                unsafe { crate::jit::source_rir(u, id as u32) }.unwrap()
            });
            let mut checks = lower("live_app::checks");
            let null_tests = |f: &Func| f.blocks.iter().flat_map(|b| b.insts)
                .filter(|i| matches!(i, Inst::ICmpI(Cond::Eq, _, _, _, 0))).count();
            assert_eq!(null_tests(&checks), 3, "{}", checks.dump());
            assert!(relax_backend::passes::fold_nonnull(&mut checks));
            assert_eq!(null_tests(&checks), 2, "{}", checks.dump());
            let count = lower("live_app::count");
            // Exclude reloads of the &Vec itself from its stack slot.
            let entry = count.blocks.insts(0);
            let fields: Vec<_> = entry.iter().filter_map(|i| {
                let Inst::Load(_, d, base, _) = *i else { return None };
                if entry.iter().any(|i| matches!(*i, Inst::SlotAddr(p, _) if p == base)) { return None; }
                Some(count.has(d, NONNULL))
            }).collect();
            assert_eq!(fields, [false, false, true, false], "len, cap, iterator data and len: {}", count.dump());
        });
    }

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
        f.blocks.at_mut(entry as usize).push(Inst::Iconst(x, 0), 0);
        f.blocks[entry as usize].term = Term::Jump(head);
        f.blocks.at_mut(head as usize).push(Inst::ICmpI(Cond::Ne, false, c, x, 0), 0);
        f.blocks[head as usize].term = Term::Branch(c, body, entry);
        f.blocks.at_mut(body as usize).push(Inst::Iconst(y, 1), 0);
        f.blocks.at_mut(body as usize).push(Inst::Mov(x, y), 0);
        assert_eq!(rir_writes(&f, &[], x), 2, "x: Iconst in the entry block, Mov in the loop");
        assert_eq!(rir_writes(&f, &[], y), 1);
        assert_eq!(rir_writes(&f, &[], c), 1);
        f.params.push(y.into());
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
            assert_eq!(rir.aux().hints, want, "the hints of `{name}`: got `{}`, want `{want}`", rir.aux().hints);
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

/// An `extern "C-unwind"` function called by name unwinds into its caller's cleanup, through O3
/// and into the machine code's call sites; an `extern "C"` one has no unwind edge.
#[test]
#[cfg(feature = "cross-backends")]
fn a_foreign_c_unwind_call_keeps_its_cleanup() {
    isolated_test!(a_foreign_c_unwind_call_keeps_its_cleanup);
    use crate::aot_kernel::KernelArch;
    use relax_backend::rir::IpSummary;
    use relax_codegen::opt;
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("foreign_c_unwind", r#"#![no_std]
        #[lang = "drop"] pub trait Drop { fn drop(&mut self); }
        extern "C-unwind" { #[link_name = "relax_absent_crosses"] fn crosses(); }
        extern "C" { #[link_name = "relax_absent_stays"] fn stays(); }
        struct Guard<'a>(&'a mut u32);
        impl Drop for Guard<'_> { fn drop(&mut self) { *self.0 = 7; } }
        pub fn unwinds(x: &mut u32) { let _guard = Guard(x); unsafe { crosses() } }
        pub fn aborts(x: &mut u32) { let _guard = Guard(x); unsafe { stays() } }
    "#, &["unwinds", "aborts"], false);
    let options = u.prog.session.options.clone();
    let up: *mut Unit = &mut *u;
    for (id, unwinds) in [(ids[0], true), (ids[1], false)] {
        // SAFETY: the owner holds the pinned unit while it lowers.
        let mut f = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::source_rir(up, id) }).unwrap();
        // the foreign call, and whether its block ends in an Invoke
        let foreign = |f: &Func| -> Vec<bool> {
            f.blocks.iter().filter(|b| b.insts.last().and_then(|i| f.ops.as_call(i)).is_some_and(|c| matches!(c.callee, Callee::CHost(..))))
                .map(|b| matches!(b.term, Term::Invoke(..))).collect()
        };
        let invokes = |f: &Func| f.blocks.iter().filter(|b| matches!(b.term, Term::Invoke(..))).count();
        // (the guard's own drop never unwinds)
        let nounwind = |_: u32| true;
        let summary = |f: &Func| opt::summarize_body(f, &|_| IpSummary::UNKNOWN, &|_| IpSummary::UNKNOWN, &nounwind);
        f.verify().unwrap();
        if unwinds { assert_eq!(foreign(&f), [true], "{}", f.dump()); }
        assert_eq!(invokes(&f), unwinds as usize, "{}", f.dump());
        opt::demote_invokes(&mut f, &nounwind);
        assert_eq!(invokes(&f), unwinds as usize, "demoted: {}", f.dump());
        assert_eq!(summary(&f).is_nounwind(), !unwinds);
        let o3 = crate::jit::AotO3::new(&options, &[], None, &nounwind, 0);
        o3.optimize(id, "caller", &mut f, &|_, _| false, false, crate::jit::Tier1Opts::aot_kernel());
        f.verify().unwrap();
        assert_eq!(invokes(&f), unwinds as usize, "after O3: {}", f.dump());
        assert_eq!(summary(&f).is_nounwind(), !unwinds);
        for arch in [KernelArch::X86_64, KernelArch::Aarch64] {
            let (_, frames) = crate::aot_resident::emit_function(&options, &mut f.clone(), arch, None).unwrap();
            assert_eq!(frames.iter().map(|f| f.sites.len()).sum::<usize>(), unwinds as usize, "{arch:?}");
        }
    }
}

/// Which results return in registers, and as what (`ret_parts`): the RIR signature of each fn.
#[test]
fn small_payload_enums_return_in_registers() {
    isolated_test!(small_payload_enums_return_in_registers);
    crate::borrowck::lazy::disable_gandalf();
    const FNS: &[(&str, &[Cls])] = &[
        ("opt", &[Cls::I, Cls::I]), ("float", &[Cls::I, Cls::F64]), ("three", &[Cls::I, Cls::F64, Cls::I]),
        ("same", &[Cls::I, Cls::I]), ("mixed", &[Cls::I, Cls::I]), ("nested", &[Cls::I, Cls::I]), ("niche", &[Cls::I, Cls::I]),
        ("held", &[Cls::I, Cls::I]), ("host", &[]), ("host_unit", &[]), ("in_host", &[]), ("overlap", &[]), ("many", &[]), ("array", &[]), ("big", &[]), ("c", &[]), ("union", &[]),
        ("odd", &[Cls::I, Cls::I]), ("apart", &[Cls::I, Cls::I, Cls::F32]), ("signs", &[Cls::I, Cls::I]), ("widths", &[]),
    ];
    let (mut u, ids) = crate::jit::tests::unit_of("ret_parts", r#"#![no_std]
        pub enum Opt<T> { None, Some(T) }
        pub enum Res<T, E> { Ok(T), Err(E) }
        pub struct Pair { a: u64, b: u32 }
        pub struct Held { o: Opt<u32>, z: () }
        pub union Bits { a: u64, b: (u64, u64) }
        #[repr(C)] pub enum C { A(u64), B(u64) }
        pub fn opt() -> Opt<u64> { Opt::Some(1) }
        pub fn float() -> Opt<f64> { Opt::Some(1.0) }
        pub fn three() -> Res<f64, u32> { Res::Err(1) }
        pub fn same() -> Res<u64, u64> { Res::Err(1) }
        pub fn mixed() -> Res<f64, u64> { Res::Err(1) }
        pub fn nested() -> Res<u64, Opt<u64>> { Res::Err(Opt::Some(1)) }
        pub fn niche() -> Opt<Opt<u32>> { Opt::Some(Opt::Some(1)) }
        pub fn held() -> Held { Held { o: Opt::Some(1), z: () } }
        pub struct Host { p: u64 } pub struct HostUnit;
        pub fn host() -> Host { loop {} }
        pub fn host_unit() -> HostUnit { loop {} }
        pub fn in_host() -> (Host, u32) { loop {} }
        pub fn overlap() -> Res<u64, [u8; 3]> { Res::Ok(1) }
        pub fn many() -> Opt<(u32, u32, u32)> { Opt::None }
        pub fn array() -> Opt<[u32; 2]> { Opt::None }
        pub fn big() -> Opt<Pair> { Opt::Some(Pair { a: 1, b: 2 }) }
        pub fn union() -> Bits { Bits { a: 1 } }
        pub extern "C" fn c() -> C { C::A(1) }
        #[repr(u8)] pub enum Odd { A(u16), B }
        pub enum Apart { A(u8), B(f32) }
        #[repr(C)] pub enum Signs { A(i32), B(u32) }
        #[repr(C)] pub enum Widths { A(u32), B(u64) }
        pub fn odd() -> Odd { Odd::A(1) }
        pub fn apart() -> Apart { Apart::B(1.0) }
        pub fn signs() -> Signs { Signs::A(1) }
        pub fn widths() -> Widths { Widths::A(1) }
    "#, &FNS.iter().map(|f| f.0).collect::<Vec<_>>(), false);
    // `Host` and `HostUnit` as a provided crate's types: Relax knows their size alone.
    for (&id, &(name, _)) in ids.iter().zip(FNS) {
        if !matches!(name, "host" | "host_unit") { continue; }
        let FnKey::Inst(f, _) = *u.fns[id as usize].key() else { panic!("{name}") };
        let TyKind::Adt(d, ..) = u.tcx.tys.kind(u.tcx.fn_sig(&u.prog, f).unwrap().ret) else { panic!("{name}") };
        u.lay.opaque.insert(*d, (8, 8));
    }
    let up: *mut Unit = &mut *u;
    for (&id, &(name, rets)) in ids.iter().zip(FNS) {
        // SAFETY: the owner holds the pinned unit while it lowers.
        let f = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::source_rir(up, id) }).unwrap();
        f.verify().unwrap();
        assert_eq!((f.rets(), f.sret().is_some()), (rets, rets.is_empty()), "{name}: {}", f.dump());
        // the parts stay inside the value (a caller stores them in a slot of its size)
        let FnKey::Inst(d, _) = *u.fns[id as usize].key() else { panic!("{name}") };
        let ret = u.tcx.fn_sig(&u.prog, d).unwrap().ret;
        for x in crate::lower::ret_parts(&u, ret).unwrap_or_default() {
            let n = match x.mem { Mem::Int(n, _) => n as u32, Mem::F32 => 4, Mem::F64 => 8 };
            assert!(x.off + n <= u.layout_of(ret).size, "{name}: {x:?}");
        }
        // the inliner does not price the loads of the result registers
        assert_eq!(f.aux().guard_size.insts > 0, !rets.is_empty(), "{name}: {}", f.dump());
    }
}

/// Small enums keep their values through every kind of call: direct, fn pointer, trait object,
/// closure, constructor as a function, generic code shared by equal layouts, `?`, unwinding,
/// an async poll and an `extern "C"` body.
#[test]
fn small_payload_enums_cross_every_call() {
    isolated_test!(small_payload_enums_cross_every_call);
    let source = r#"
use std::hint::black_box as bb;
use std::future::Future;
use std::num::NonZeroU32;
use std::task::{Context, Poll, Waker};
#[derive(Clone, Copy, PartialEq, Debug)] pub enum Exc { Thrown(u64), Budget }
#[derive(Clone, Copy, PartialEq, Debug)] pub enum Val { I(i32), F(f32), B(bool), Nil }
#[derive(Clone, Copy, PartialEq, Debug)] pub struct Held { v: Option<i16>, n: i32 }
#[repr(u8)] #[derive(Clone, Copy, PartialEq, Debug)] pub enum Odd { A(u16), B }
#[derive(Clone, Copy, PartialEq, Debug)] pub enum Apart { A(u8), B(f32) }
#[repr(C)] #[derive(Clone, Copy, PartialEq, Debug)] pub enum Signs { A(i32), B(u32) }
#[repr(C)] #[derive(Clone, Copy, PartialEq, Debug)] pub enum Widths { A(u32), B(u64) }
#[inline(never)] fn odd(n: u64) -> Odd { if n & 1 == 0 { Odd::A(!(n as u16)) } else { Odd::B } }
#[inline(never)] fn apart(n: u64) -> Apart { if n & 1 == 0 { Apart::A(!(n as u8)) } else { Apart::B(n as f32 - 0.5) } }
#[inline(never)] fn signs(n: u64) -> Signs { if n & 1 == 0 { Signs::A(-(n as i32) - 1) } else { Signs::B(!(n as u32)) } }
#[inline(never)] fn widths(n: u64) -> Widths { if n & 1 == 0 { Widths::A(!(n as u32)) } else { Widths::B(!n) } }
#[inline(never)] fn opt(n: u64) -> Option<u64> { if n & 1 == 0 { Some(n) } else { None } }
#[inline(never)] fn res(n: u64) -> Result<f64, u32> { if n & 1 == 0 { Ok(n as f64 + 0.5) } else { Err(n as u32) } }
#[inline(never)] fn mixed(n: u64) -> Result<f64, u64> { if n & 1 == 0 { Ok(-0.25) } else { Err(!n) } }
#[inline(never)] fn exc(n: u64) -> Result<u64, Exc> { match n % 3 { 0 => Ok(n), 1 => Err(Exc::Thrown(n)), _ => Err(Exc::Budget) } }
#[inline(never)] fn val(n: u64) -> Val { match n % 4 { 0 => Val::I(-7), 1 => Val::F(1.5), 2 => Val::B(true), _ => Val::Nil } }
#[inline(never)] fn held(n: u64) -> Held { Held { v: if n & 1 == 0 { Some(-3) } else { None }, n: -(n as i32) } }
#[inline(never)] fn niche(n: u64) -> Option<Option<NonZeroU32>> { match n % 3 { 0 => None, 1 => Some(None), _ => Some(NonZeroU32::new(n as u32)) } }
#[inline(never)] fn owned(n: u64) -> Option<Box<u64>> { (n > 3).then(|| Box::new(n)) }
#[inline(never)] fn question(n: u64) -> Result<u64, Exc> { Ok(exc(n)? + 1) }
#[inline(never)] fn identity<T>(t: T) -> T { bb(t) }
#[inline(never)] fn last<T: Copy>(v: &[T]) -> Option<T> { v.last().copied() }
#[inline(never)] fn panics(n: u64) -> Option<u64> { let _b = Box::new(n); if n == 9 { panic!("nine") } Some(n) }
extern "C" fn c_body(n: u64) -> Option<u64> { opt(n) }
trait Get { fn get(&self, n: u64) -> Option<u64>; fn res(&self, n: u64) -> Result<u64, Exc>; }
struct A; struct B(u64);
impl Get for A { fn get(&self, n: u64) -> Option<u64> { opt(n) } fn res(&self, n: u64) -> Result<u64, Exc> { exc(n) } }
impl Get for B { fn get(&self, n: u64) -> Option<u64> { Some(self.0 + n) } fn res(&self, _: u64) -> Result<u64, Exc> { Err(Exc::Thrown(self.0)) } }
struct Twice(u8);
impl Future for Twice { type Output = u64; fn poll(mut self: std::pin::Pin<&mut Self>, _: &mut Context<'_>) -> Poll<u64> {
    self.0 += 1; if self.0 < 3 { Poll::Pending } else { Poll::Ready(41) } } }
async fn waits(n: u64) -> u64 { let kept = opt(n); let got = Twice(0).await; got + kept.unwrap_or(1) }
pub fn entry(out: &mut u64) {
    *out = 0;
    for n in 0..12u64 {
        let n = bb(n);
        let even = n & 1 == 0;
        assert_eq!(opt(n), if even { Some(n) } else { None });
        assert_eq!(res(n), if even { Ok(n as f64 + 0.5) } else { Err(n as u32) });
        assert_eq!(mixed(n), if even { Ok(-0.25) } else { Err(!n) });
        let want = match n % 3 { 0 => Ok(n), 1 => Err(Exc::Thrown(n)), _ => Err(Exc::Budget) };
        assert_eq!(exc(n), want);
        assert_eq!(question(n), want.map(|x| x + 1));
        assert_eq!(val(n), [Val::I(-7), Val::F(1.5), Val::B(true), Val::Nil][n as usize % 4]);
        assert_eq!(held(n), Held { v: even.then_some(-3), n: -(n as i32) });
        assert_eq!(niche(n), [None, Some(None), Some(NonZeroU32::new(n as u32))][n as usize % 3]);
        assert_eq!(owned(n), (n > 3).then(|| Box::new(n)));
        let f: fn(u64) -> Option<u64> = bb(opt); assert_eq!(f(n), opt(n));
        let c: extern "C" fn(u64) -> Option<u64> = bb(c_body); assert_eq!((c(n), c_body(n)), (opt(n), opt(n)));
        let make: fn(u64) -> Option<u64> = bb(Some); assert_eq!(make(n), Some(n));
        let thrown: fn(u64) -> Exc = bb(Exc::Thrown); assert_eq!(thrown(n), Exc::Thrown(n));
        for g in [&A as &dyn Get, &B(n)] { let g = bb(g); *out += g.get(n).unwrap_or(5) + g.res(n).unwrap_or(7); }
        let k = bb(3); let closure = move |x: u64| if x > k { Some(x - k) } else { None };
        let boxed: Box<dyn Fn(u64) -> Option<u64>> = bb(Box::new(closure));
        assert_eq!((closure(n), boxed(n)), (n.checked_sub(4).map(|x| x + 1), closure(n)));
        let owned_once = Box::new(n);
        let once: Box<dyn FnOnce(u64) -> Option<u64>> = bb(Box::new(move |x| opt(*owned_once + x)));
        assert_eq!(once(2), opt(n + 2));
        let mut calls = 0;
        let mut count = |x: u64| { calls += 1; res(x) };
        let each: &mut dyn FnMut(u64) -> Result<f64, u32> = bb(&mut count);
        assert_eq!((each(n), each(n + 1)), (res(n), res(n + 1)));
        assert_eq!(calls, 2);
        // neighbours keep their bytes when a value of an odd size is stored
        assert_eq!([odd(n), odd(n + 1), odd(n)], if even { [Odd::A(!(n as u16)), Odd::B, Odd::A(!(n as u16))] } else { [Odd::B, Odd::A(!(n as u16 + 1)), Odd::B] });
        assert_eq!([apart(n), apart(n + 1)], if even { [Apart::A(!(n as u8)), Apart::B(n as f32 + 0.5)] } else { [Apart::B(n as f32 - 0.5), Apart::A(!(n as u8 + 1))] });
        assert_eq!(signs(n), if even { Signs::A(-(n as i32) - 1) } else { Signs::B(!(n as u32)) });
        assert_eq!(widths(n), if even { Widths::A(!(n as u32)) } else { Widths::B(!n) });
        // the same generic code at types of one size and alignment
        assert_eq!(identity(opt(n)), opt(n)); assert_eq!(identity(exc(n)), exc(n)); assert_eq!(identity(mixed(n)), mixed(n));
        assert_eq!(identity((n, n + 1)), (n, n + 1)); assert_eq!(identity([n, 2]), [n, 2]);
        assert_eq!(last(&[opt(n), opt(n + 1)]), Some(opt(n + 1))); assert_eq!(last(&[(n, 1)]), Some((n, 1)));
        assert_eq!(last::<u64>(&[]), None);
        assert_eq!(std::panic::catch_unwind(|| panics(n)).ok(), (n != 9).then_some(Some(n)));
        let mut task = Box::pin(waits(n));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(task.as_mut().poll(&mut cx).is_pending() && task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(task.as_mut().poll(&mut cx), Poll::Ready(41 + opt(n).unwrap_or(1)));
    }
}
"#;
    crate::reload_async_tests::live_app("small_enum_calls", &[("lib.rs", source)], &["entry"], |call, _| {
        // A: the even n (30) and 5 for each odd one (30), the Ok n (18) and 7 for each Err (56).
        // B: 2n (132) and 7 each (84).
        assert_eq!(call("entry"), 30 + 30 + 18 + 56 + 132 + 84);
    });
}

/// `extern "C"` trait methods keep their C ABI through a trait object and through a fn pointer of
/// the trait object's method: a small enum, a result in memory, float and by-value struct arguments.
#[test]
fn extern_c_trait_methods_cross_a_trait_object() {
    isolated_test!(extern_c_trait_methods_cross_a_trait_object);
    let source = r#"
use std::hint::black_box as bb;
#[repr(C)] #[derive(Clone, Copy, PartialEq, Debug)] pub enum Small { A(u32), B }
#[repr(C)] #[derive(Clone, Copy, PartialEq, Debug)] pub struct Point { x: f32, y: f32 }
#[repr(C)] #[derive(Clone, Copy, PartialEq, Debug)] pub struct Big { a: u64, b: u64, c: u64 }
pub trait Host {
    extern "C" fn small(&self, n: u32) -> Small;
    extern "C" fn turn(&self, p: Point) -> Point;
    extern "C" fn big(&self, b: Big, n: u64) -> Big;
}
pub struct H(u32);
impl Host for H {
    extern "C" fn small(&self, n: u32) -> Small { if n & 1 == 0 { Small::A(self.0 + n) } else { Small::B } }
    extern "C" fn turn(&self, p: Point) -> Point { Point { x: -p.y, y: p.x + self.0 as f32 } }
    extern "C" fn big(&self, b: Big, n: u64) -> Big { Big { a: b.c, b: b.a + n, c: b.b + self.0 as u64 } }
}
static HOST: H = H(40);
pub fn entry(out: &mut u64) {
    *out = 0;
    let (p, b) = (Point { x: 1.5, y: 2.5 }, Big { a: 1, b: 2, c: 3 });
    let (turned, moved) = (Point { x: -2.5, y: 41.5 }, Big { a: 3, b: 8, c: 42 });
    let host: &'static dyn Host = bb(&HOST);
    let small: extern "C" fn(&(dyn Host + 'static), u32) -> Small = bb(<dyn Host>::small);
    let turn: extern "C" fn(&(dyn Host + 'static), Point) -> Point = bb(<dyn Host>::turn);
    let big: extern "C" fn(&(dyn Host + 'static), Big, u64) -> Big = bb(<dyn Host>::big);
    let own: extern "C" fn(&H, u32) -> Small = bb(<H as Host>::small);
    for n in 0..4u32 {
        let want = if n & 1 == 0 { Small::A(40 + n) } else { Small::B };
        assert_eq!([host.small(n), small(host, n), own(&HOST, n), HOST.small(n)], [want; 4]);
        assert_eq!([host.turn(p), turn(host, p)], [turned; 2]);
        assert_eq!([host.big(b, 7), big(host, b, 7)], [moved; 2]);
        *out += 1;
    }
}
"#;
    crate::reload_async_tests::live_app("extern_c_dyn", &[("lib.rs", source)], &["entry"], |call, _| {
        assert_eq!(call("entry"), 4);
    });
}
