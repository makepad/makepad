//! Hand-built MIR plus an independent symbolic walker. Drop invokes the generated
//! shim; only destructor calls and dyn's virtual dispatch are primitive events.
use crate::types::AliasTyKind;
use crate::types::{AliasTy};
use super::*;
use super::elaborate_drops::elaborate_drops;
use super::elaborate_drop::integer;
use super::fixtures::{assign_kind, call_to, drop_to, switch_to};
use crate::mir::place_table::fixture::{self, project};
use crate::mir::shim::build_drop_shim;
use crate::types::{TyKind};
use std::collections::{HashMap, HashSet};

struct Provider { prog: Program, tcx: Tcx, fail: Option<TyId>, copy: HashSet<TyId> }
impl DropProvider for Provider {
    fn tcx(&self) -> &Tcx { &self.tcx }
    fn program(&self) -> &Program { &self.prog }
    fn typing_env(&self) -> crate::tcx::TypingEnv { crate::tcx::TypingEnv::fully_monomorphized(&self.prog) }
    // rustc_ty_utils/src/needs_drop.rs:108,193; ty/util.rs:1493.
    // This is the authorized test query, not a new production needs_drop path.
    fn needs_drop(&self, ty: TyId) -> Result<bool, DropError> {
        if self.fail == Some(ty) { return Err(DropError::Query(ty)); }
        if self.copy.contains(&ty) { return Ok(false); }
        match self.tcx.tys.kind(ty) {
            TyKind::Adt(def, _, _) => {
                let adt = &self.tcx.adts[def];
                if self.adt_destructor(*def).is_some() { return Ok(true); }
                if adt.is_union() || adt.is_manually_drop() { return Ok(false); }
                for (v, variant) in adt.variants.iter().enumerate() {
                    for i in 0..variant.fields.len() {
                        let ty = self.field_ty(ty, if adt.is_enum() { Some(VariantIdx(v as u32)) } else { None }, FieldIdx(i as u32))?;
                        if self.needs_drop(ty)? { return Ok(true); }
                    }
                }
                Ok(false)
            }
            TyKind::Tuple(fields) => { for &field in self.tcx.tys.list(*fields) { if self.needs_drop(field)? { return Ok(true); } } Ok(false) }
            TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty: captures, .. }) => self.needs_drop(*captures),
            TyKind::Array(elem, len) => {
                let zero = len.try_to_target_usize(&self.tcx.tys) == Some(0);
                if zero { Ok(false) } else { self.needs_drop(*elem) }
            }
            TyKind::Slice(elem) => self.needs_drop(*elem),
            TyKind::Param(_) | TyKind::Alias(_, AliasTy { kind: AliasTyKind::Projection { .. }, .. }) | TyKind::Alias(_, AliasTy { kind: AliasTyKind::Opaque { .. }, .. }) | TyKind::Dyn(..) => Ok(true),
            _ => Ok(false),
        }
    }
}
impl Provider {
    fn new() -> Self {
        let sess = &std::sync::Arc::new(crate::Session::default());
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file = std::env::temp_dir().join(format!("relax-drop-{}-{id}.rs", std::process::id()));
        std::fs::write(&file, r#"
            #[lang = "drop"] trait Cleanup { fn release(&mut self); }
            struct D; impl Cleanup for D { fn release(&mut self) {} }
            struct E; impl Cleanup for E { fn release(&mut self) {} }
            struct Pair(D, E);
            struct WithDrop(D, E); impl Cleanup for WithDrop { fn release(&mut self) {} }
            #[repr(i8)] enum Choice { A(D, E) = -3, B(E) = 7, Empty = 20 }
            struct NonNull<T: ?Sized>(*mut T);
            #[lang = "owned_box"] struct Heap<T: ?Sized>(NonNull<T>);
            // The symbolic heap below supplies this toy deallocation primitive.
            extern "C" { fn deallocate(ptr: *mut u8); }
            impl<T: ?Sized> Cleanup for Heap<T> { fn release(&mut self) { unsafe { deallocate(self.0.0 as *mut u8); } } }
            struct VecLike; impl Cleanup for VecLike { fn release(&mut self) {} }
            struct Tail<T: ?Sized>(D, T); impl<T: ?Sized> Cleanup for Tail<T> { fn release(&mut self) {} }
            union Manual<T> { value: T }
            #[lang = "manually_drop"] struct Suppress<T>(T);
            trait Object {}
            fn glue<T: ?Sized>(ptr: *mut T) {}
            fn produce() -> D { D }
        "#).unwrap();
        let mut prog = Program::new(sess);
        prog.load_crate("drop_test", file.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        std::fs::remove_file(file).unwrap(); prog.resolve_imports();
        let mut tcx = Tcx::new(); tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        Self { prog, tcx, fail: None, copy: HashSet::new() }
    }
    fn def(&self, name: &str) -> DefId {
        for i in 0..self.prog.defs.len() { let d = DefId(i as u32); if self.prog.name(d) == name { return d; } }
        panic!("missing test definition {name}")
    }
    fn adt(&self, name: &str, args: Vec<TyId>) -> TyId { self.tcx.tys.intern(TyKind::Adt(self.def(name), self.tcx.tys.mk_list(&args), crate::types::RegionArgsId::EMPTY)) }
    fn d(&self) -> TyId { self.adt("D", vec![]) }
    fn e(&self) -> TyId { self.adt("E", vec![]) }
    fn shim(&self, ty: TyId) -> Body {
        let b = build_drop_shim(self, self.def("glue"), ty).unwrap(); valid(self, &b); b
    }
}
fn valid(p: &Provider, b: &Body) {
    assert_eq!(b.phase, MirPhase::Runtime(RuntimePhase::Initial));
    assert!(validate::validate(b, &p.tcx).is_empty(), "{:?}\n{}", validate::validate(b, &p.tcx), pretty::print_body(&p.prog, &p.tcx, "test", b));
}
fn local(n: u32) -> Place { Place::local(Local(n)) }
fn field(place: &Place, i: u32, ty: TyId) -> Place { project(*place, PlaceElem::Field(FieldIdx(i), ty)) }
fn stmt(lhs: Place, value: Rvalue) -> Statement { Statement { source_info: SourceInfo::default(), kind: assign_kind(lhs, value) } }
fn block(statements: Vec<Statement>, kind: TerminatorKind) -> BasicBlockData {
    BasicBlockData { statements, is_cleanup: false, terminator: Some(Terminator { source_info: SourceInfo::default(), kind }) }
}
fn body(p: &Provider, types: &[TyId], args: u32, blocks: Vec<BasicBlockData>) -> Body {
    let mut b = p.shim(p.tcx.tys.unit);
    b.phase = MirPhase::Built; b.source.kind = BodyKind::Fn; b.local_decls.clear(); b.arg_count = args; b.basic_blocks = blocks;
    b.arena = fixture::arena();
    for (i, &ty) in types.iter().enumerate() {
        b.local_decls.push(LocalDecl { ty, source_info: SourceInfo::default(), mutability: Mutability::Mut,
            user_ty: Vec::new(), local_info: LocalInfo::Boring,
            kind: if i == 0 { LocalKind::Return } else if i <= args as usize { LocalKind::Arg } else { LocalKind::Temp } });
    }
    b
}
fn drop(place: Place, target: u32) -> TerminatorKind {
    drop_to(place, BasicBlock(target), UnwindAction::Continue, false)
}
fn go(target: u32) -> TerminatorKind { TerminatorKind::Goto { target: BasicBlock(target) } }
fn branch(discr: Operand, no: u32, yes: u32) -> TerminatorKind {
    switch_to(discr, vec![0], vec![BasicBlock(no)], BasicBlock(yes))
}
fn elaborate(p: &Provider, b: &mut Body) { elaborate_drops(b, p).unwrap(); valid(p, b); }

#[derive(Clone, Debug, PartialEq, Eq)]
struct Address { name: String, meta: u64, start: u64 }
impl Address { fn new(name: &str, meta: u64) -> Self { Self { name: name.into(), meta, start: 0 } } }
#[derive(Clone, Debug)]
enum Value { Int(u128), Ptr(Address), Object(Address), Uninit }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit { Return, Panic, Abort }
#[derive(Clone, Debug, PartialEq, Eq)]
struct Event { ty: TyId, at: Address }
struct Walker<'a> {
    p: &'a Provider, memory: HashMap<String, Value>, events: Vec<Event>, panic_at: Vec<usize>,
    dynamic: HashMap<u64, TyId>, virtual_calls: usize, steps: usize, frames: usize,
    produce_panics: bool, live_allocations: HashSet<String>, frees: Vec<String>,
}
impl<'a> Walker<'a> {
    fn new(p: &'a Provider) -> Self {
        Self { p, memory: HashMap::new(), events: Vec::new(), panic_at: Vec::new(), dynamic: HashMap::new(),
            virtual_calls: 0, steps: 0, frames: 0, produce_panics: false, live_allocations: HashSet::new(), frees: Vec::new() }
    }
    fn heap(&mut self, name: &str, inner: &str, meta: u64) {
        assert!(self.live_allocations.insert(inner.into()));
        self.memory.insert(format!("{name}.0"), Value::Ptr(Address::new(inner, meta)));
    }
    fn address(&self, projs: &ProjTable, place: &Place, locals: &[Value], frame: usize) -> Address {
        let mut addr = match &locals[place.local.0 as usize] {
            Value::Object(a) => a.clone(), _ => Address::new(&format!("f{frame}_{}", place.local.0), 0),
        };
        for (i, elem) in projs.elems(place.proj).iter().enumerate() {
            match elem {
                PlaceElem::Deref => {
                    let value = if i == 0 { locals[place.local.0 as usize].clone() } else { self.read(&addr) };
                    addr = match value {
                        Value::Ptr(a) => a,
                        Value::Object(a) => {
                            let Value::Ptr(pointee) = self.memory[&format!("{}.0", a.name)].clone() else { panic!("Box pointer") };
                            pointee
                        }
                        other => panic!("deref {other:?}"),
                    };
                }
                PlaceElem::Field(f, _) => { addr.name.push_str(&format!(".{}", f.0)); addr.start = 0; }
                PlaceElem::Downcast(_, v) => { addr.name.push_str(&format!(".v{}", v.0)); }
                PlaceElem::Index(l) => {
                    let Value::Int(n) = locals[l.0 as usize] else { panic!("index not int"); };
                    addr.name.push_str(&format!("[{}]", addr.start + n as u64)); addr.start = 0;
                }
                PlaceElem::ConstantIndex { offset, min_length, from_end: false } => {
                    addr.name.push_str(&format!("[{}]", addr.start + offset.get(*min_length))); addr.start = 0;
                }
                PlaceElem::Subslice { from, to, from_end: false } => { let from = from.get(*to); addr.start += from; addr.meta = to - from; }
                PlaceElem::OpaqueCast(_) | PlaceElem::Subtype(_) => (),
                _ => panic!("unsupported walker projection {elem:?}"),
            }
        }
        addr
    }
    fn read(&self, addr: &Address) -> Value { self.memory.get(&addr.name).cloned().unwrap_or(Value::Object(addr.clone())) }
    fn op(&self, arena: &MirArena, op: &Operand, locals: &[Value], frame: usize) -> Value {
        match op {
            Operand::Copy(p) | Operand::Move(p) => {
                if p.proj.is_empty() { locals[p.local.0 as usize].clone() } else { self.read(&self.address(&arena.projs, p, locals, frame)) }
            }
            Operand::Constant(c) => match arena[*c].const_ {
                Const::Val(ConstValue::Scalar(Scalar::Int(int)), _) => Value::Int(int.bits()),
                Const::Val(ConstValue::ZeroSized, _) => Value::Int(0),
                _ => panic!("unsupported walker constant"),
            },
            Operand::RuntimeChecks(_) => Value::Int(0),
        }
    }
    fn run(&mut self, b: &Body, args: Vec<Value>) -> Exit {
        valid(self.p, b);
        self.frames += 1; let frame = self.frames;
        let mut locals = vec![Value::Uninit; b.local_decls.len()];
        for (i, arg) in args.into_iter().enumerate() { locals[i + 1] = arg; }
        let mut bb = BasicBlock(0);
        loop {
            self.steps += 1; assert!(self.steps < 20000, "walker loop");
            let block = &b.basic_blocks[bb.0 as usize];
            for s in &block.statements {
                let Some((dest, rv)) = s.kind.as_assign(&b.arena) else { continue; };
                let value = match rv {
                    Rvalue::Use(op) => self.op(&b.arena, op, &locals, frame),
                    Rvalue::Ref(_, _, p) | Rvalue::RawPtr(_, p) => Value::Ptr(self.address(&b.arena.projs, p, &locals, frame)),
                    Rvalue::Cast(kind, op, _) => {
                        let mut val = self.op(&b.arena, op, &locals, frame);
                        if matches!(kind, CastKind::PointerCoercion(PointerCoercion::Unsize, _)) {
                            let (Operand::Move(p) | Operand::Copy(p)) = op else { panic!() };
                            let t = p.ty(b, &self.p.tcx).unwrap().ty;
                            let (TyKind::Ptr(_, array) | TyKind::Ref(_, array, _)) = self.p.tcx.tys.kind(t) else { panic!() };
                            let TyKind::Array(_, len) = self.p.tcx.tys.kind(*array) else { panic!() };
                            let Value::Ptr(ref mut a) = val else { panic!() }; a.meta = len.try_to_target_usize(&self.p.tcx.tys).unwrap();
                        }
                        val
                    }
                    Rvalue::UnaryOp(UnOp::PtrMetadata, op) => {
                        let Value::Ptr(a) = self.op(&b.arena, op, &locals, frame) else { panic!() }; Value::Int(a.meta as u128)
                    }
                    Rvalue::BinaryOp(op, operands) => {
                        let Value::Int(a) = self.op(&b.arena, &operands.0, &locals, frame) else { panic!() };
                        let Value::Int(c) = self.op(&b.arena, &operands.1, &locals, frame) else { panic!() };
                        Value::Int(match op { BinOp::Add => a + c, BinOp::Eq => (a == c) as u128, _ => panic!() })
                    }
                    Rvalue::Discriminant(p) => {
                        let mut a = self.address(&b.arena.projs, p, &locals, frame); a.name.push_str(".disc"); self.read(&a)
                    }
                    _ => panic!("unsupported walker rvalue {rv:?}"),
                };
                if dest.proj.is_empty() { locals[dest.local.0 as usize] = value; }
                else { self.memory.insert(self.address(&b.arena.projs, dest, &locals, frame).name, value); }
            }
            let (result, target, unwind) = match &block.terminator.as_ref().unwrap().kind {
                TerminatorKind::Goto { target } => { bb = *target; continue; }
                TerminatorKind::SwitchInt { discr, targets } => {
                    let Value::Int(n) = self.op(&b.arena, discr, &locals, frame) else { panic!("uninitialized flag") };
                    let targets = &b.arena[*targets];
                    let case = b.arena[targets.values].iter().position(|&v| v == n);
                    bb = case.map_or(targets.otherwise, |i| b.arena[targets.targets][i]);
                    continue;
                }
                TerminatorKind::Return => return Exit::Return,
                TerminatorKind::UnwindResume => return Exit::Panic,
                TerminatorKind::UnwindTerminate(_) => return Exit::Abort,
                TerminatorKind::Drop(id) => {
                    let DropTerm { place, target, unwind, .. } = &b.arena[*id];
                    let ty = place.ty(b, &self.p.tcx).unwrap().ty;
                    let addr = self.address(&b.arena.projs, place, &locals, frame);
                    (self.drop_value(ty, addr), Some(*target), *unwind)
                }
                TerminatorKind::Call(id) => {
                    let CallTerm { func, args, target, unwind, destination, .. } = &b.arena[*id];
                    let Operand::Constant(c) = func else { panic!() };
                    let Const::Val(_, ty) = b.arena[*c].const_ else { panic!() };
                    let TyKind::FnDef(def, tys, _) = self.p.tcx.tys.kind(ty) else { panic!() };
                    let tys = self.p.tcx.tys.list(*tys);
                    let result = if *def == self.p.def("produce") {
                        if self.produce_panics { Exit::Panic } else {
                            locals[destination.local.0 as usize] = Value::Object(Address::new("produced", 0)); Exit::Return
                        }
                    } else {
                        let Value::Ptr(addr) = self.op(&b.arena, &b.arena[*args][0], &locals, frame) else { panic!() };
                        if *def == self.p.def("glue") { self.drop_value(tys[0], addr) }
                        else {
                            // A Drop trait call, resolved by Self rather than impl parameter order.
                            assert_eq!(self.p.prog.def(*def).parent, self.p.tcx.lang_items.get(crate::lang_items::LangItem::Drop).unwrap());
                            if let TyKind::Adt(def, _, _) = self.p.tcx.tys.kind(tys[0]) {
                                if self.p.is_box(*def) {
                                    let Value::Ptr(pointee) = &self.memory[&format!("{}.0", addr.name)] else { panic!() };
                                    assert!(self.live_allocations.remove(&pointee.name), "double deallocation");
                                    self.frees.push(pointee.name.clone());
                                }
                            }
                            self.events.push(Event { ty: tys[0], at: addr });
                            if self.panic_at.contains(&(self.events.len() - 1)) { Exit::Panic } else { Exit::Return }
                        }
                    };
                    (result, *target, *unwind)
                }
                other => panic!("unexpected walker terminator {other:?}"),
            };
            match result {
                Exit::Return => bb = target.unwrap(),
                Exit::Abort => return Exit::Abort,
                Exit::Panic => match unwind {
                    UnwindAction::Cleanup(target) => bb = target,
                    UnwindAction::Continue => return Exit::Panic,
                    UnwindAction::Terminate(_) => return Exit::Abort,
                    UnwindAction::Unreachable => panic!("unreachable unwind taken"),
                },
            }
        }
    }
    fn drop_value(&mut self, ty: TyId, addr: Address) -> Exit {
        for free in &self.frees {
            assert!(addr.name != *free && !addr.name.starts_with(&format!("{free}."))
                && !addr.name.starts_with(&format!("{free}[")), "drop after deallocation");
        }
        if matches!(self.p.tcx.tys.kind(ty), TyKind::Dyn(..)) {
            self.virtual_calls += 1;
            let concrete = self.dynamic[&addr.meta];
            return self.drop_value(concrete, addr);
        }
        let b = self.p.shim(ty); self.run(&b, vec![Value::Ptr(addr)])
    }
    fn names(&self) -> Vec<&str> { self.events.iter().map(|e| e.at.name.as_str()).collect() }
}

#[test]
fn destructor_before_fields_and_remaining_fields_on_unwind() {
    let p = Provider::new(); let ty = p.adt("WithDrop", vec![]); let b = p.shim(ty);
    for panic in [None, Some(0), Some(1), Some(2)] {
        let mut w = Walker::new(&p); if let Some(n) = panic { w.panic_at.push(n); }
        assert_eq!(w.run(&b, vec![Value::Ptr(Address::new("s", 0))]), if panic.is_some() { Exit::Panic } else { Exit::Return });
        assert_eq!(w.names(), ["s", "s.0", "s.1"]);
        assert_eq!(w.events[0].ty, ty); assert_eq!(w.events[1].ty, p.d()); assert_eq!(w.events[2].ty, p.e());
    }
    let mut w = Walker::new(&p); w.panic_at = vec![0, 1];
    assert_eq!(w.run(&b, vec![Value::Ptr(Address::new("s", 0))]), Exit::Abort);
    assert_eq!(w.names(), ["s", "s.0"]);
}

#[test]
fn partial_struct_move_drops_only_remaining_field() {
    let p = Provider::new(); let ty = p.adt("Pair", vec![]);
    let mut b = body(&p, &[p.tcx.tys.unit, ty, p.d()], 1, vec![
        block(vec![stmt(local(2), Rvalue::Use(Operand::Move(field(&local(1), 0, p.d()))))], drop(local(1), 1)),
        block(vec![], TerminatorKind::Return),
    ]);
    elaborate(&p, &mut b);
    let mut w = Walker::new(&p); assert_eq!(w.run(&b, vec![Value::Object(Address::new("s", 0))]), Exit::Return);
    assert_eq!(w.names(), ["s.1"]);
}

#[test]
fn conditional_move_flag_is_initialized_cleared_and_tested() {
    let p = Provider::new(); let ty = p.adt("Pair", vec![]);
    let mut b = body(&p, &[p.tcx.tys.unit, ty, p.tcx.tys.bool_, p.d()], 2, vec![
        block(vec![], branch(Operand::Copy(local(2)), 2, 1)),
        block(vec![stmt(local(3), Rvalue::Use(Operand::Move(field(&local(1), 0, p.d()))))], go(2)),
        block(vec![], drop(local(1), 3)), block(vec![], TerminatorKind::Return),
    ]);
    elaborate(&p, &mut b);
    assert_eq!(b.local_decls.len(), 5, "one ambiguous field needs one flag");
    for moved in [0, 1] {
        let mut w = Walker::new(&p);
        assert_eq!(w.run(&b, vec![Value::Object(Address::new("s", 0)), Value::Int(moved)]), Exit::Return);
        assert_eq!(w.names(), if moved == 0 { vec!["s.0", "s.1"] } else { vec!["s.1"] });
    }
}

#[test]
fn enum_signed_discriminants_select_the_active_ladder() {
    let p = Provider::new(); let b = p.shim(p.adt("Choice", vec![]));
    for (disc, expected) in [(253, vec!["e.v0.0", "e.v0.1"]), (7, vec!["e.v1.0"]), (20, vec![])] {
        for panic in [false, true] {
            let mut w = Walker::new(&p); w.memory.insert("e.disc".into(), Value::Int(disc)); if panic { w.panic_at.push(0); }
            let out = w.run(&b, vec![Value::Ptr(Address::new("e", 0))]);
            assert_eq!(out, if panic && !expected.is_empty() { Exit::Panic } else { Exit::Return });
            assert_eq!(w.names(), expected);
        }
    }
}

#[test]
fn owned_box_contents_then_deallocation_including_unwind() {
    let p = Provider::new(); let inner = p.adt("Pair", vec![]); let heap = p.adt("Heap", vec![inner]);
    let b = p.shim(heap);
    for panic in [None, Some(0), Some(1)] {
        let mut w = Walker::new(&p); w.heap("b", "p", 0); if let Some(n) = panic { w.panic_at.push(n); }
        assert_eq!(w.run(&b, vec![Value::Ptr(Address::new("b", 0))]), if panic.is_some() { Exit::Panic } else { Exit::Return });
        assert_eq!(w.names(), ["p.0", "p.1", "b"]); assert_eq!(w.events[2].ty, heap);
        assert_eq!(w.frees, ["p"]); assert!(w.live_allocations.is_empty());
    }
}

#[test]
fn moved_box_pointee_retains_exactly_one_deallocation() {
    let p = Provider::new(); let inner = p.adt("Pair", vec![]); let heap = p.adt("Heap", vec![inner]);
    for whole in [false, true] {
        let pointee = project(local(1), PlaceElem::Deref);
        let moved = if whole { pointee } else { field(&pointee, 0, p.d()) };
        let mut b = body(&p, &[p.tcx.tys.unit, heap, if whole { inner } else { p.d() }], 1, vec![
            block(vec![stmt(local(2), Rvalue::Use(Operand::Move(moved)))], drop(local(1), 1)),
            block(vec![], TerminatorKind::Return),
        ]);
        elaborate(&p, &mut b);
        for panic in [false, true] {
            let mut w = Walker::new(&p); w.heap("b", "p", 0); if panic && !whole { w.panic_at.push(0); }
            assert_eq!(w.run(&b, vec![Value::Object(Address::new("b", 0))]), if panic && !whole { Exit::Panic } else { Exit::Return });
            assert_eq!(w.names(), if whole { vec!["b"] } else { vec!["p.1", "b"] });
            assert_eq!(w.frees, ["p"]); assert!(w.live_allocations.is_empty());
        }
    }
}

#[test]
fn array_shim_delegates_to_slice_and_slice_cleanup_advances() {
    let p = Provider::new(); let array = p.tcx.tys.intern(TyKind::Array(p.d(), p.tcx.tys.const_usize(3)));
    let b = p.shim(array);
    assert_eq!(b.basic_blocks.len(), 2);
    assert!(matches!(b.basic_blocks[0].terminator.as_ref().unwrap().kind, TerminatorKind::Call { .. }));
    for ty in [array, p.tcx.tys.intern(TyKind::Slice(p.d()))] {
        for panic in [None, Some(0), Some(1), Some(2)] {
            let mut w = Walker::new(&p); if let Some(i) = panic { w.panic_at.push(i); }
            assert_eq!(w.drop_value(ty, Address::new("a", 3)), if panic.is_some() { Exit::Panic } else { Exit::Return });
            assert_eq!(w.names(), ["a[0]", "a[1]", "a[2]"]);
        }
    }
    let slice = p.tcx.tys.intern(TyKind::Slice(p.d()));
    let mut w = Walker::new(&p); assert_eq!(w.drop_value(slice, Address::new("a", 0)), Exit::Return); assert!(w.events.is_empty());
}

#[test]
fn box_slice_dyn_and_unsized_tail_keep_metadata_and_cleanup() {
    let p = Provider::new();
    let slice = p.tcx.tys.intern(TyKind::Slice(p.d()));
    let dyn_ty = p.tcx.tys.intern(TyKind::Dyn(p.def("Object"), Default::default(), Default::default(), crate::types::RegionArgsId::EMPTY, crate::types::RegionId::ERASED, 0, Default::default()));
    for inner in [slice, dyn_ty, p.adt("Tail", vec![slice]), p.adt("Tail", vec![dyn_ty])] {
        let tail = matches!(p.tcx.tys.kind(inner), TyKind::Adt(..));
        let is_dyn = inner == dyn_ty || inner == p.adt("Tail", vec![dyn_ty]);
        let meta = if is_dyn { 42 } else { 3 };
        let heap = p.adt("Heap", vec![inner]); let b = p.shim(heap);
        for panic in [false, true] {
            let mut w = Walker::new(&p); w.dynamic.insert(42, p.e()); w.heap("b", "p", meta);
            if panic { w.panic_at.push(if tail { 1 } else { 0 }); }
            assert_eq!(w.run(&b, vec![Value::Ptr(Address::new("b", 0))]), if panic { Exit::Panic } else { Exit::Return });
            let expected = match (tail, is_dyn) {
                (false, false) => vec!["p[0]", "p[1]", "p[2]", "b"],
                (false, true) => vec!["p", "b"],
                (true, false) => vec!["p", "p.0", "p.1[0]", "p.1[1]", "p.1[2]", "b"],
                (true, true) => vec!["p", "p.0", "p.1", "b"],
            };
            assert_eq!(w.names(), expected); assert_eq!(w.events.last().unwrap().ty, heap);
            assert_eq!(w.frees, ["p"]); assert!(w.live_allocations.is_empty());
            if tail { assert_eq!(w.events[0].at.meta, meta, "DST destructor receives metadata"); }
            assert_eq!(w.virtual_calls, if is_dyn { 1 } else { 0 });
        }
    }
    let b = p.shim(dyn_ty);
    assert!(b.basic_blocks.iter().any(|b| matches!(b.terminator.as_ref().unwrap().kind, TerminatorKind::Drop { .. })));
}

#[test]
fn tuple_box_and_vec_shim_and_closure_capture_storage() {
    let p = Provider::new(); let heap = p.adt("Heap", vec![p.d()]); let vec_ty = p.adt("VecLike", vec![]);
    let tuple = p.tcx.tys.intern(TyKind::Tuple(p.tcx.tys.mk_list(&[heap, vec_ty])));
    let sig = p.tcx.tys.intern(TyKind::FnPtr(p.tcx.tys.mk_list(&[]), p.tcx.tys.unit, crate::types::FnHeader::RUST, 0));
    let owner = p.tcx.tys.intern(TyKind::FnDef(p.def("produce"), p.tcx.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
    let closure = p.tcx.tys.intern(TyKind::Closure(0, 123, crate::types::ClosureArgs { parent_args: owner, closure_kind_ty: p.tcx.tys.prim(crate::program::Prim::I8), closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: tuple }));
    for ty in [tuple, closure] {
        let mut w = Walker::new(&p); w.heap("t.0", "p", 0);
        assert_eq!(w.drop_value(ty, Address::new("t", 0)), Exit::Return);
        assert_eq!(w.names(), ["p", "t.0", "t.1"]); assert_eq!(w.events[2].ty, vec_ty);
    }
}

#[test]
fn query_semantics_empty_glue_and_failure_leave_body_unchanged() {
    let mut p = Provider::new();
    for ty in [p.tcx.tys.unit, p.tcx.tys.intern(TyKind::Array(p.d(), p.tcx.tys.const_usize(0))), p.adt("Manual", vec![p.d()]), p.adt("Suppress", vec![p.d()])] {
        let b = p.shim(ty); assert_eq!(b.basic_blocks.len(), 1); assert!(matches!(b.basic_blocks[0].terminator.as_ref().unwrap().kind, TerminatorKind::Return));
    }
    let param = p.tcx.tys.intern(TyKind::Param(0));
    assert!(p.needs_drop(param).unwrap()); p.copy.insert(param); assert!(!p.needs_drop(param).unwrap());
    assert!(p.needs_drop(p.tcx.tys.intern(TyKind::Slice(p.d()))).unwrap());
    assert!(p.needs_drop(p.tcx.tys.intern(TyKind::Array(p.d(), p.tcx.tys.const_usize(3)))).unwrap(), "ZST element with Drop still drops");
    let mut b = body(&p, &[p.tcx.tys.unit, p.d()], 1, vec![block(vec![], drop(local(1), 1)), block(vec![], TerminatorKind::Return)]);
    let original = format!("{b:?}"); p.fail = Some(p.d());
    assert_eq!(elaborate_drops(&mut b, &p), Err(DropError::Query(p.d())));
    assert_eq!(format!("{b:?}"), original);
    assert!(matches!(build_drop_shim(&p, p.def("glue"), p.d()), Err(DropError::Query(_))));
}

#[test]
fn conditional_whole_move_and_reinitialization_update_one_flag() {
    let p = Provider::new();
    for reinit in [false, true] {
        let mut statements = vec![stmt(local(3), Rvalue::Use(Operand::Move(local(1))))];
        if reinit { statements.push(stmt(local(1), Rvalue::Use(Operand::Move(local(3))))); }
        let mut b = body(&p, &[p.tcx.tys.unit, p.d(), p.tcx.tys.bool_, p.d()], 2, vec![
            block(vec![], branch(Operand::Copy(local(2)), 2, 1)), block(statements, go(2)),
            block(vec![], drop(local(1), 3)), block(vec![], TerminatorKind::Return),
        ]);
        b.phase = MirPhase::Analysis(AnalysisPhase::PostCleanup);
        elaborate(&p, &mut b);
        assert_eq!(b.local_decls.len(), if reinit { 4 } else { 5 });
        for moved in [0, 1] {
            let mut w = Walker::new(&p);
            assert_eq!(w.run(&b, vec![Value::Object(Address::new("d", 0)), Value::Int(moved)]), Exit::Return);
            assert_eq!(w.names(), if reinit || moved == 0 { vec!["d"] } else { vec![] });
        }
    }
}

#[test]
fn call_return_flag_is_only_set_on_success_and_not_on_a_shared_edge() {
    let p = Provider::new();
    let func = fixture::with(|a| super::elaborate_drop::function(a, &p, p.def("produce"), &[], Span::default()));
    let mut cleanup_drop = block(vec![], drop_to(local(2), BasicBlock(5), UnwindAction::Terminate(UnwindTerminateReason::InCleanup), false)); cleanup_drop.is_cleanup = true;
    let mut resume = block(vec![], TerminatorKind::UnwindResume); resume.is_cleanup = true;
    let mut b = body(&p, &[p.tcx.tys.unit, p.tcx.tys.bool_, p.d()], 1, vec![
        block(vec![], branch(Operand::Copy(local(1)), 2, 1)),
        block(vec![], call_to(func, vec![], local(2), Some(BasicBlock(2)), UnwindAction::Cleanup(BasicBlock(4)), CallSource::Normal, Span::default(), vec![])),
        block(vec![], drop(local(2), 3)), block(vec![], TerminatorKind::Return), cleanup_drop, resume,
    ]);
    elaborate(&p, &mut b);
    let target = b.basic_blocks[1].terminator.as_ref().unwrap().kind.as_call(&b.arena).unwrap().target.unwrap();
    assert_ne!(target, BasicBlock(2), "critical return edge must be split");
    for called in [0, 1] {
        for panic in [false, true] {
            let mut w = Walker::new(&p); w.produce_panics = panic;
            assert_eq!(w.run(&b, vec![Value::Int(called)]), if called == 1 && panic { Exit::Panic } else { Exit::Return });
            assert_eq!(w.names(), if called == 1 && !panic { vec!["produced"] } else { vec![] });
        }
    }
    // The edge is split in a body without drops too, and nothing else changes.
    let mut resume = block(vec![], TerminatorKind::UnwindResume); resume.is_cleanup = true;
    let mut b = body(&p, &[p.tcx.tys.unit, p.tcx.tys.bool_, p.d()], 1, vec![
        block(vec![], branch(Operand::Copy(local(1)), 2, 1)),
        block(vec![], call_to(func, vec![], local(2), Some(BasicBlock(2)), UnwindAction::Cleanup(BasicBlock(3)), CallSource::Normal, Span::default(), vec![])),
        block(vec![], TerminatorKind::Return), resume,
    ]);
    elaborate(&p, &mut b);
    assert_eq!(b.basic_blocks[1].terminator.as_ref().unwrap().kind.as_call(&b.arena).unwrap().target, Some(BasicBlock(4)));
    assert_eq!((b.basic_blocks.len(), b.local_decls.len()), (5, 3));
    assert!(matches!(b.basic_blocks[4].terminator.as_ref().unwrap().kind, TerminatorKind::Goto { target: BasicBlock(2) }));
}

#[test]
fn untracked_index_replacement_is_unconditional() {
    let p = Provider::new(); let array = p.tcx.tys.intern(TyKind::Array(p.d(), p.tcx.tys.const_usize(3)));
    let place = project(local(1), PlaceElem::Index(Local(2)));
    let mut b = body(&p, &[p.tcx.tys.unit, array, p.tcx.tys.usize_], 2, vec![
        block(vec![], drop_to(place, BasicBlock(1), UnwindAction::Continue, true)),
        block(vec![], TerminatorKind::Return),
    ]);
    elaborate(&p, &mut b); assert_eq!(b.local_decls.len(), 3);
    let mut w = Walker::new(&p);
    assert_eq!(w.run(&b, vec![Value::Object(Address::new("a", 0)), Value::Int(1)]), Exit::Return);
    assert_eq!(w.names(), ["a[1]"]);
}

#[test]
fn partially_moved_array_uses_reference_partition_order_and_cleanup() {
    let p = Provider::new(); let array = p.tcx.tys.intern(TyKind::Array(p.d(), p.tcx.tys.const_usize(5)));
    let moved = project(local(1), PlaceElem::constant_index(2, 5, false));
    let mut b = body(&p, &[p.tcx.tys.unit, array, p.d()], 1, vec![
        block(vec![stmt(local(2), Rvalue::Use(Operand::Move(moved)))], drop(local(1), 1)),
        block(vec![], TerminatorKind::Return),
    ]);
    elaborate(&p, &mut b);
    for panic in [None, Some(0), Some(1), Some(2)] {
        let mut w = Walker::new(&p); if let Some(i) = panic { w.panic_at.push(i); }
        assert_eq!(w.run(&b, vec![Value::Object(Address::new("a", 0))]), if panic.is_some() { Exit::Panic } else { Exit::Return });
        // rustc elaborate_drop.rs:1167 reverses the tracked-index/rest-range
        // partitions; each range itself goes through forward slice glue.
        assert_eq!(w.names(), ["a[3]", "a[4]", "a[0]", "a[1]"]);
    }
}

#[test]
fn enum_body_partial_move_and_untracked_variant_fallback() {
    let p = Provider::new(); let ty = p.adt("Choice", vec![]);
    let variant = project(local(1), PlaceElem::Downcast(None, VariantIdx(0)));
    let mut b = body(&p, &[p.tcx.tys.unit, ty, p.tcx.tys.u8_, p.d()], 1, vec![
        block(vec![stmt(local(2), Rvalue::Discriminant(local(1)))], switch_to(Operand::Copy(local(2)), vec![253], vec![BasicBlock(1)], BasicBlock(2))),
        block(vec![stmt(local(3), Rvalue::Use(Operand::Move(field(&variant, 0, p.d()))))], go(2)),
        block(vec![], drop(local(1), 3)), block(vec![], TerminatorKind::Return),
    ]);
    elaborate(&p, &mut b);
    for (disc, expected) in [(253, vec!["e.v0.1"]), (7, vec!["e.v1.0"]), (20, vec![])] {
        let mut w = Walker::new(&p); w.memory.insert("e.disc".into(), Value::Int(disc));
        assert_eq!(w.run(&b, vec![Value::Object(Address::new("e", 0))]), Exit::Return); assert_eq!(w.names(), expected);
    }
}

#[test]
fn dead_drop_and_unreachable_cleanup_are_pruned_without_flags() {
    let p = Provider::new();
    let mut resume = block(vec![], TerminatorKind::UnwindResume); resume.is_cleanup = true;
    let mut cleanup = block(vec![], drop_to(local(1), BasicBlock(3), UnwindAction::Terminate(UnwindTerminateReason::InCleanup), false)); cleanup.is_cleanup = true;
    let mut b = body(&p, &[p.tcx.tys.unit, p.d()], 0, vec![
        block(vec![], drop_to(local(1), BasicBlock(1), UnwindAction::Cleanup(BasicBlock(2)), false)),
        block(vec![], TerminatorKind::Return), cleanup, resume,
    ]);
    elaborate(&p, &mut b); assert_eq!(b.local_decls.len(), 2);
    assert!(matches!(b.basic_blocks[0].terminator.as_ref().unwrap().kind, TerminatorKind::Goto { target: BasicBlock(1) }));
    let mut w = Walker::new(&p); assert_eq!(w.run(&b, vec![]), Exit::Return); assert!(w.events.is_empty());
}

#[test]
fn mir_patch_insertions_share_original_locations_and_source_info() {
    let p = Provider::new(); let mut b = p.shim(p.tcx.tys.unit);
    let source = SourceInfo { span: Span { file: 1, lo: 10, hi: 20 }, scope: SourceScope(0) };
    b.basic_blocks[0].terminator.as_mut().unwrap().source_info = source;
    let mut patch = super::patch::MirPatch::new(&b);
    let temp = patch.temp(p.tcx.tys.bool_, source);
    for bits in [0, 1, 0] {
        let value = Rvalue::Use(integer(&mut b.arena, p.tcx.tys.bool_, bits, 1, source.span));
        patch.assign(&mut b.arena, Location::default(), Place::local(temp), value);
    }
    let resume = patch.exit(UnwindAction::Continue, source); assert_eq!(patch.exit(UnwindAction::Continue, source), resume);
    patch.apply(&mut b); valid(&p, &b);
    let mut values = Vec::new();
    for s in &b.basic_blocks[0].statements {
        assert_eq!(s.source_info, source);
        let Some((_, Rvalue::Use(Operand::Constant(c)))) = s.kind.as_assign(&b.arena) else { panic!() };
        let Const::Val(ConstValue::Scalar(Scalar::Int(int)), _) = b.arena[*c].const_ else { panic!() }; values.push(int.bits());
    }
    assert_eq!(values, [0, 1, 0]);
}

#[test]
fn conditional_owned_box_partial_move_preserves_master_flag() {
    let p = Provider::new(); let inner = p.adt("Pair", vec![]); let heap = p.adt("Heap", vec![inner]);
    let mut b = body(&p, &[p.tcx.tys.unit, heap, p.tcx.tys.bool_, heap, p.d()], 2, vec![
        block(vec![], branch(Operand::Copy(local(2)), 1, 2)),
        block(vec![stmt(local(3), Rvalue::Use(Operand::Move(local(1))))], go(3)),
        block(vec![stmt(local(4), Rvalue::Use(Operand::Move(field(&project(local(1), PlaceElem::Deref), 0, p.d()))))], go(3)),
        block(vec![], drop(local(1), 4)), block(vec![], TerminatorKind::Return),
    ]);
    elaborate(&p, &mut b);
    for retained in [0, 1] {
        let mut w = Walker::new(&p); w.heap("b", "p", 0);
        assert_eq!(w.run(&b, vec![Value::Object(Address::new("b", 0)), Value::Int(retained)]), Exit::Return);
        assert_eq!(w.names(), if retained == 0 { vec![] } else { vec!["p.1", "b"] });
        assert_eq!(w.frees, if retained == 0 { vec![] } else { vec!["p"] });
        assert_eq!(w.live_allocations.len(), if retained == 0 { 1 } else { 0 });
    }
    let heap = p.adt("Heap", vec![p.tcx.tys.u8_]); let mut w = Walker::new(&p); w.heap("b", "p", 0);
    assert_eq!(w.drop_value(heap, Address::new("b", 0)), Exit::Return);
    assert_eq!(w.names(), ["b"]); assert_eq!(w.frees, ["p"]);
}

#[test]
fn body_unwind_actions_preserve_cleanup_policy() {
    let p = Provider::new();
    for unwind in [UnwindAction::Continue, UnwindAction::Unreachable, UnwindAction::Terminate(UnwindTerminateReason::Abi)] {
        let mut b = body(&p, &[p.tcx.tys.unit, p.d()], 1, vec![
            block(vec![], drop_to(local(1), BasicBlock(1), unwind, false)),
            block(vec![], TerminatorKind::Return),
        ]);
        elaborate(&p, &mut b);
        let TerminatorKind::Drop(id) = b.basic_blocks[0].terminator.as_ref().unwrap().kind else { panic!() };
        let UnwindAction::Cleanup(exit) = b.arena[id].unwind else { panic!() };
        match (unwind, &b.basic_blocks[exit.0 as usize].terminator.as_ref().unwrap().kind) {
            (UnwindAction::Continue, TerminatorKind::UnwindResume) |
            (UnwindAction::Unreachable, TerminatorKind::Unreachable) |
            (UnwindAction::Terminate(UnwindTerminateReason::Abi), TerminatorKind::UnwindTerminate(UnwindTerminateReason::Abi)) => (),
            _ => panic!("wrong unwind destination"),
        }
        let mut w = Walker::new(&p); assert_eq!(w.run(&b, vec![Value::Object(Address::new("d", 0))]), Exit::Return);
        if unwind != UnwindAction::Unreachable {
            let mut w = Walker::new(&p); w.panic_at.push(0);
            assert_eq!(w.run(&b, vec![Value::Object(Address::new("d", 0))]), if unwind == UnwindAction::Continue { Exit::Panic } else { Exit::Abort });
        }
    }
}

mod ctfe_shaping {
    use crate::mir::*;
    use crate::mir::place_table::fixture;
    use crate::mir::transform::{self, fixtures::*};

    fn go(target: u32) -> TerminatorKind { TerminatorKind::Goto { target: BasicBlock(target) } }
    fn branch(discr: Operand, yes: u32, no: u32) -> TerminatorKind {
        switch_to(discr, vec![1], vec![BasicBlock(yes)], BasicBlock(no))
    }
    fn counters(block: &BasicBlockData) -> usize {
        block.statements.iter().filter(|s| matches!(s.kind, StatementKind::ConstEvalCounter)).count()
    }

    #[test]
    fn ctfe_limit_calls_back_edges_reachability_and_source_info() {
        let fx = Fx::new("");
        let f = zst(fx.fn_ty("cf"));
        let unwind_call = call_to(f, vec![], local(2), Some(BasicBlock(9)), UnwindAction::Cleanup(BasicBlock(12)), CallSource::Normal, Span::default(), vec![]);
        let tail_call = fixture::with(|a| a.tail_call(TailCallTerm { func: f, args: Run::EMPTY, fn_span: Span::default(), arg_spans: Run::EMPTY }));
        let mut b = body(fx.def("cf"), BodyKind::Fn, fx.u8(), &[fx.u8()], &[fx.u8()], vec![
            block(vec![], switch_to(copy(1), vec![0, 1, 2], vec![BasicBlock(1), BasicBlock(4), BasicBlock(6)], BasicBlock(9))),
            block(vec![], branch(copy(1), 2, 3)),
            block(vec![], go(1)),                         // loop latch
            block(vec![], unwind_call),                  // call without back edge
            block(vec![], branch(copy(1), 5, 9)),
            block(vec![], call(f, vec![], local(2), 4)), // call AND back edge
            block(vec![], go(7)),                        // do-while body
            block(vec![], branch(copy(1), 6, 8)),         // do-while condition/latch
            block(vec![], tail_call),
            block(vec![], TerminatorKind::Return),
            block(vec![], go(10)),                       // unreachable loop
            block(vec![], call(f, vec![], local(2), 9)),  // unreachable call
            cleanup_block(vec![], go(13)),
            cleanup_block(vec![], branch(copy(1), 12, 14)), // reachable only by unwind
            cleanup_block(vec![], TerminatorKind::UnwindResume),
        ]);
        for (i, block) in b.basic_blocks.iter_mut().enumerate() {
            block.terminator.as_mut().unwrap().source_info.span.lo = i as u32 + 10;
        }
        transform::ctfe_limit::ctfe_limit(&mut b);
        for (i, expected, property) in [
            (0, 0, "entry split"), (1, 0, "while header"), (2, 1, "loop latch"),
            (3, 1, "call without back edge"), (4, 0, "call-loop header"),
            (5, 1, "call and back edge must share one counter"), (6, 0, "do-while body"),
            (7, 1, "do-while latch"), (8, 1, "tail call"), (9, 0, "return"),
            (10, 0, "unreachable loop"), (11, 0, "unreachable call"),
            (12, 0, "cleanup loop header"), (13, 1, "unwind successors must be reachable"),
            (14, 0, "unwind resume"),
        ] {
            let block = &b.basic_blocks[i];
            assert_eq!(counters(block), expected, "{property}: counter multiplicity");
            if expected != 0 {
                let last = block.statements.last().unwrap();
                assert!(matches!(last.kind, StatementKind::ConstEvalCounter), "{property}: counter must be last");
                assert_eq!(last.source_info, block.terminator.as_ref().unwrap().source_info,
                    "{property}: counter must use terminator source_info");
            }
        }
    }

    #[test]
    fn cleanup_removes_analysis_facts_and_keeps_real_edges() {
        let fx = Fx::new("");
        let ptr = fx.tcx.tys.intern(crate::types::TyKind::Ptr(false, fx.u8()));
        let mut b = body(fx.def("cf"), BodyKind::Fn, fx.u8(), &[ptr], &[ptr], vec![
            block(vec![
                stmt(fake_read(FakeReadCause::ForLet(None), local(1))),
                assign(local(2), borrow(BorrowKind::Fake(FakeBorrowKind::Shallow), local(1))),
                stmt(StatementKind::BackwardIncompatibleDropHint { place: local(1), reason: BackwardIncompatibleDropReason::Edition2024 }),
                assign(local(2), Rvalue::Cast(CastKind::PointerCoercion(PointerCoercion::MutToConstPointer,
                    CoercionSource::Implicit), copy(1), ptr)),
                assign(local(2), Rvalue::Cast(CastKind::PointerCoercion(PointerCoercion::ArrayToPointer,
                    CoercionSource::Implicit), copy(1), ptr)),
                stmt(StatementKind::PlaceMention(local(1))),
            ], TerminatorKind::FalseEdge { real_target: BasicBlock(1), imaginary_target: BasicBlock(2) }),
            block(vec![], TerminatorKind::FalseUnwind { real_target: BasicBlock(2), unwind: UnwindAction::Cleanup(BasicBlock(3)) }),
            block(vec![], TerminatorKind::Return),
            cleanup_block(vec![], TerminatorKind::UnwindResume),
        ]);
        transform::cleanup_post_borrowck::cleanup_post_borrowck(&mut b);
        assert!(matches!(b.basic_blocks[0].terminator.as_ref().unwrap().kind, TerminatorKind::Goto { target: BasicBlock(1) }),
            "FalseEdge must retain only its real target");
        assert!(matches!(b.basic_blocks[1].terminator.as_ref().unwrap().kind, TerminatorKind::Goto { target: BasicBlock(2) }),
            "FalseUnwind must retain only its real target");
        assert!(b.basic_blocks[0].statements[..3].iter().all(|s| matches!(s.kind, StatementKind::Nop)),
            "fake read, fake borrow and incompatible-drop hint must become Nop");
        for i in [3, 4] {
            assert!(matches!(b.basic_blocks[0].statements[i].kind.as_assign(&b.arena), Some((_, Rvalue::Cast(CastKind::PtrToPtr, ..)))),
                "pointer coercion {i} must become an ordinary pointer cast");
        }
        assert!(matches!(b.basic_blocks[0].statements[5].kind, StatementKind::PlaceMention(_)),
            "PlaceMention must survive until RemovePlaceMention");
        transform::remove_place_mention::remove_place_mention(&mut b);
        assert_eq!(b.basic_blocks[0].statements.len(), 2, "RemovePlaceMention must also remove Nops and retain casts");
    }

    #[test]
    fn intrinsic_calls_lower_to_mir_and_diverging_casts_keep_their_statement() {
        let fx = Fx::new(r#"
            mod intrinsic_decls {
                pub fn assume(x: bool) {}
                pub fn wrapping_add(a: u8, b: u8) -> u8 { a }
                pub fn transmute(x: u8) -> u8 { x }
            }
            pub fn ordinary(a: u8) -> u8 { a }
        "#);
        let mut b = body(fx.def("cf"), BodyKind::Fn, fx.u8(), &[], &[fx.tcx.tys.unit], vec![
            block(vec![], call(zst(fx.fn_ty("assume")), vec![int(fx.tcx.tys.bool_, 1)], local(1), 1)),
            block(vec![], call(zst(fx.fn_ty("wrapping_add")), vec![int(fx.u8(), 2), int(fx.u8(), 3)], local(0), 2)),
            block(vec![], call(zst(fx.fn_ty("ordinary")), vec![copy(0)], local(0), 3)),
            block(vec![], TerminatorKind::Return),
        ]);
        let source = SourceInfo { span: Span { lo: 8, hi: 13, ..Span::default() }, scope: SourceScope(0) };
        b.basic_blocks[1].terminator.as_mut().unwrap().source_info = source;
        transform::lower_intrinsics::lower_intrinsics(&fx.prog, &fx.tcx, &mut b);
        assert!(matches!(b.basic_blocks[0].statements[0].kind,
            StatementKind::Intrinsic(NonDivergingIntrinsic::Assume(_))), "assume must lower to an intrinsic statement");
        assert!(matches!(b.basic_blocks[1].statements[0].kind.as_assign(&b.arena),
            Some((_, Rvalue::BinaryOp(BinOp::Add, _)))), "wrapping_add must lower to BinaryOp::Add");
        for (i, target) in [(0, BasicBlock(1)), (1, BasicBlock(2))] {
            assert!(matches!(b.basic_blocks[i].terminator.as_ref().unwrap().kind, TerminatorKind::Goto { target: t } if t == target),
                "intrinsic {i} must keep the normal target as Goto");
        }
        assert_eq!(b.basic_blocks[1].statements[0].source_info, source, "lowered assignment must preserve call source_info");
        assert!(matches!(b.basic_blocks[2].terminator.as_ref().unwrap().kind, TerminatorKind::Call { .. }),
            "ordinary function must remain a call");

        let divergent = call_to(zst(fx.fn_ty("transmute")), vec![int(fx.u8(), 1)], local(0), None, UnwindAction::Continue, CallSource::Normal, Span::default(), vec![Span::default()]);
        b.basic_blocks = vec![block(vec![], divergent)];
        b.arena = fixture::arena();
        transform::lower_intrinsics::lower_intrinsics(&fx.prog, &fx.tcx, &mut b);
        assert!(matches!(b.basic_blocks[0].terminator.as_ref().unwrap().kind, TerminatorKind::Unreachable),
            "transmute without a return target must become Unreachable");
        assert!(matches!(b.basic_blocks[0].statements[0].kind.as_assign(&b.arena), Some((_, Rvalue::Cast(CastKind::Transmute, ..)))),
            "diverging transmute must retain its cast for CTFE diagnostics");
    }

    #[test]
    fn ctfe_shape_counts_call_loop_once_and_shapes_promoteds_without_counters() {
        let fx = Fx::new("");
        let mut b = body(fx.def("cf"), BodyKind::Fn, fx.u8(), &[fx.tcx.tys.bool_], &[], vec![
            block(vec![], go(1)),
            block(vec![], branch(copy(1), 2, 3)),
            block(vec![stmt(StatementKind::PlaceMention(local(1)))], call(zst(fx.fn_ty("cf")), vec![], local(0), 4)),
            block(vec![], TerminatorKind::Return),
            block(vec![], drop_(local(0), 5)), // scalar drop must disappear before counting
            block(vec![], go(1)),             // return guard must collapse into the back edge
        ]);
        b.phase = MirPhase::Analysis(AnalysisPhase::Initial);
        let mut promoted = body(fx.def("cf"), BodyKind::Promoted(fx.def("cf"), PromotedId(0)),
            fx.u8(), &[], &[], vec![
                block(vec![stmt(StatementKind::PlaceMention(local(0)))], call(zst(fx.fn_ty("cf")), vec![], local(0), 1)),
                block(vec![], TerminatorKind::Return),
            ]);
        promoted.phase = MirPhase::Analysis(AnalysisPhase::Initial);
        b.promoted.push(promoted);
        transform::ctfe_shape(&fx.prog, &fx.tcx, fx.env, &mut b).expect("call loop and promoted must shape successfully");
        assert_eq!(b.phase, MirPhase::Runtime(RuntimePhase::PostCleanup), "outer body must finish runtime cleanup");
        let calls: Vec<_> = b.basic_blocks.iter().filter(|bb| matches!(bb.terminator.as_ref().unwrap().kind, TerminatorKind::Call { .. })).collect();
        assert_eq!(calls.len(), 1, "ordinary call must survive shaping");
        assert_eq!(counters(calls[0]), 1, "call plus loop back edge must get one counter");
        assert_eq!(b.basic_blocks.iter().map(counters).sum::<usize>(), 1, "call loop must have exactly one counter total");
        assert!(b.basic_blocks.iter().all(|bb| !matches!(bb.terminator.as_ref().unwrap().kind, TerminatorKind::Drop { .. })),
            "drop elaboration must remove the scalar drop before counter placement");
        assert!(b.basic_blocks.iter().flat_map(|bb| &bb.statements).all(|s| !matches!(s.kind, StatementKind::PlaceMention(_))),
            "outer PlaceMention must survive drop analysis then be removed");
        let promoted = &b.promoted[0];
        assert_eq!(promoted.phase, MirPhase::Runtime(RuntimePhase::PostCleanup), "promoted must also finish runtime cleanup");
        assert_eq!(promoted.basic_blocks.iter().map(counters).sum::<usize>(), 0, "promoted calls must not receive CtfeLimit");
        assert!(promoted.basic_blocks.iter().flat_map(|bb| &bb.statements).all(|s| !matches!(s.kind, StatementKind::PlaceMention(_))),
            "promoted must run RemovePlaceMention");
        let drops = transform::QueryDrops { prog: &fx.prog, tcx: &fx.tcx, env: fx.env };
        use transform::DropProvider;
        assert!(!drops.needs_drop(fx.u8()).expect("primitive drop query"), "production provider must recognize a no-drop scalar");
        assert!(drops.needs_drop(fx.adt("D")).expect("ADT drop query"), "production provider must recognize an ADT destructor");
    }
}
