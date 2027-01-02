use crate::mir::transform::fixtures::{assert_to, assign_kind, call_to, drop_to, fake_read, konst, switch_to, yield_to};
use super::visit::{MutVisitor, NonMutatingUseContext as R, PlaceContext, Visitor};
use super::*;
use crate::program::Program;
use crate::tcx::Tcx;
use super::place_table::fixture;
use crate::types::{List, TyKind};

fn local(i: u32) -> Place {
    Place::local(Local(i))
}
fn copy(i: u32) -> Operand {
    Operand::Copy(local(i))
}
fn val(ty: TyId, value: ConstValue) -> Operand {
    konst(Const::Val(value, ty))
}
fn integer(ty: TyId) -> Operand {
    val(ty, ConstValue::Scalar(Scalar::int(1, 4)))
}
fn stmt(kind: StatementKind) -> Statement {
    Statement { source_info: SourceInfo::default(), kind }
}
fn block(kind: TerminatorKind, cleanup: bool) -> BasicBlockData {
    BasicBlockData {
        statements: Vec::new(),
        terminator: Some(Terminator { source_info: SourceInfo::default(), kind }),
        is_cleanup: cleanup,
    }
}
fn body(tcx: &Tcx) -> Body {
    let mut locals = LocalDecls::with_capacity(4);
    for kind in [LocalKind::Return, LocalKind::Arg, LocalKind::Temp, LocalKind::UserVar] {
        locals.push(LocalDecl {
            ty: tcx.tys.i32_,
            mutability: Mutability::Mut,
            user_ty: Vec::new(),
            source_info: SourceInfo::default(),
            kind,
            local_info: LocalInfo::Boring,
        });
    }
    Body {
        phase: MirPhase::Built,
        source: MirSource { owner: DefId(0), kind: BodyKind::Fn },
        basic_blocks: vec![block(TerminatorKind::Return, false), block(TerminatorKind::Return, false)],
        local_decls: locals,
        source_scopes: vec![SourceScopeData { span: Span::default(), parent_scope: None }],
        user_type_annotations: vec![CanonicalUserTypeAnnotation::for_test(TyId(0), Span::default())],
        span: Span::default(),
        upvars: Vec::new(),
        allocs: AllocMap::default(),
        var_debug_info: Vec::new(),
        arg_count: 1,
        spread_arg: None,
        promoted: Vec::new(),
        coroutine: None, arena: fixture::arena(),
    }
}
fn term(body: &mut Body, kind: TerminatorKind) {
    body.basic_blocks[0].terminator.as_mut().unwrap().kind = kind;
}
fn good(body: &Body, tcx: &Tcx) {
    assert_eq!(validate::validate(&fixture::refreshed(body), tcx), Vec::new());
}
fn bad(body: &Body, tcx: &Tcx, expected: &str) {
    let errors = validate::validate(&fixture::refreshed(body), tcx);
    assert!(errors.iter().any(|e| e.message.contains(expected)), "expected {expected}, got {errors:?}");
}
fn call(tcx: &Tcx, unwind: UnwindAction) -> TerminatorKind {
    let ty = tcx.tys.intern(TyKind::FnDef(DefId(0), crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
    call_to(val(ty, ConstValue::ZeroSized), vec![copy(1)], local(0), Some(BasicBlock(1)), unwind, CallSource::Normal, Span::default(), vec![Span::default()])
}
fn cleanup_body(tcx: &Tcx) -> Body {
    let mut b = body(tcx);
    b.basic_blocks.truncate(1);
    term(&mut b, call(tcx, UnwindAction::Cleanup(BasicBlock(2))));
    b.basic_blocks.push(block(TerminatorKind::Return, false));
    b.basic_blocks.push(block(TerminatorKind::UnwindResume, true));
    b
}

#[test]
fn cfg_cleanup_call_and_drop() {
    let tcx = Tcx::new();
    let mut b = cleanup_body(&tcx);
    good(&b, &tcx);
    b.basic_blocks[1].terminator.as_mut().unwrap().kind =
        drop_to(local(2), BasicBlock(3), UnwindAction::Cleanup(BasicBlock(2)), true);
    b.basic_blocks.push(block(TerminatorKind::Return, false));
    good(&b, &tcx);
    for phase in [RuntimePhase::Initial, RuntimePhase::PostCleanup, RuntimePhase::Optimized] {
        b.phase = MirPhase::Runtime(phase);
        good(&b, &tcx);
    }
    b.basic_blocks[2].is_cleanup = false;
    bad(&b, &tcx, "cleanup invariants");
}

#[test]
fn cfg_target_range_and_missing_terminator() {
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    term(&mut b, TerminatorKind::Goto { target: BasicBlock(1) });
    good(&b, &tcx);
    term(&mut b, TerminatorKind::Goto { target: BasicBlock(10) });
    bad(&b, &tcx, "target block");
    b.basic_blocks[0].terminator = None;
    bad(&b, &tcx, "no terminator");
}

#[test]
fn cleanup_edges_preserve_status() {
    let tcx = Tcx::new();
    let mut b = cleanup_body(&tcx);
    b.basic_blocks.push(block(TerminatorKind::UnwindResume, true));
    b.basic_blocks[2].terminator.as_mut().unwrap().kind = TerminatorKind::Goto { target: BasicBlock(3) };
    good(&b, &tcx);
    term(&mut b, TerminatorKind::Goto { target: BasicBlock(2) });
    bad(&b, &tcx, "cleanup invariants");
    term(&mut b, call(&tcx, UnwindAction::Cleanup(BasicBlock(2))));
    b.basic_blocks[2].terminator.as_mut().unwrap().kind = TerminatorKind::Goto { target: BasicBlock(1) };
    bad(&b, &tcx, "cleanup invariants");
}

#[test]
fn cleanup_unwind_actions() {
    let tcx = Tcx::new();
    let mut b = cleanup_body(&tcx);
    for unwind in [
        UnwindAction::Unreachable,
        UnwindAction::Terminate(UnwindTerminateReason::InCleanup),
        UnwindAction::Terminate(UnwindTerminateReason::Abi),
    ] {
        b.basic_blocks[2].terminator.as_mut().unwrap().kind =
            drop_to(local(2), BasicBlock(2), unwind, false);
        good(&b, &tcx);
    }
    for (unwind, message) in [(UnwindAction::Continue, "unwind continue"), (UnwindAction::Cleanup(BasicBlock(2)), "cleanup invariants")] {
        b.basic_blocks[2].terminator.as_mut().unwrap().kind =
            drop_to(local(2), BasicBlock(2), unwind, false);
        bad(&b, &tcx, message);
    }
    let mut b = cleanup_body(&tcx);
    term(&mut b, call(&tcx, UnwindAction::Continue));
    good(&b, &tcx);
    term(&mut b, call(&tcx, UnwindAction::Terminate(UnwindTerminateReason::InCleanup)));
    bad(&b, &tcx, "outside cleanup");
}

#[test]
fn cleanup_terminal_rules() {
    let tcx = Tcx::new();
    let mut b = cleanup_body(&tcx);
    good(&b, &tcx);
    b.basic_blocks[2].terminator.as_mut().unwrap().kind = TerminatorKind::UnwindTerminate(UnwindTerminateReason::InCleanup);
    good(&b, &tcx);
    b.basic_blocks[2].terminator.as_mut().unwrap().kind = TerminatorKind::Return;
    bad(&b, &tcx, "return from cleanup");
    for kind in [TerminatorKind::UnwindResume, TerminatorKind::UnwindTerminate(UnwindTerminateReason::Abi)] {
        let mut b = body(&tcx);
        term(&mut b, kind);
        bad(&b, &tcx, "outside cleanup");
    }
}

#[test]
fn match_switch_unique_values_and_edges() {
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    let switch = |values: &[u128]| switch_to(copy(1), values.iter().copied(), [BasicBlock(1); 2], BasicBlock(1));
    term(&mut b, switch(&[0, 1]));
    good(&b, &tcx);
    term(&mut b, switch(&[0, 0]));
    bad(&b, &tcx, "duplicate switch");
    term(&mut b, switch(&[0]));
    bad(&b, &tcx, "count mismatch");
    term(
        &mut b,
        switch_to(copy(1), vec![], vec![], BasicBlock(4)),
    );
    bad(&b, &tcx, "target block");
}

#[test]
fn local_range_in_operands_and_projection_indices() {
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    *b.local_decls.ty_mut(Local(1)) = tcx.tys.usize_;
    *b.local_decls.ty_mut(Local(2)) = tcx.tys.intern(TyKind::Array(tcx.tys.i32_, tcx.tys.const_usize(4)));
    let p = fixture::project(local(2), PlaceElem::Index(Local(1)));
    b.basic_blocks[0].statements.push(stmt(StatementKind::PlaceMention(p)));
    good(&b, &tcx);
    let p = fixture::project(local(2), PlaceElem::Index(Local(10)));
    b.basic_blocks[0].statements[0] = stmt(StatementKind::PlaceMention(p));
    bad(&b, &tcx, "local is out of range");
    b.basic_blocks[0].statements[0] = stmt(assign_kind(local(2), Rvalue::Use(copy(10))));
    bad(&b, &tcx, "local is out of range");
}

#[test]
fn storage_live_dead_only_non_arguments() {
    let tcx = Tcx::new();
    for is_live in [true, false] {
        for i in [0, 1, 2, 3] {
            let mut b = body(&tcx);
            b.basic_blocks[0].statements.push(stmt(if is_live {
                StatementKind::StorageLive(Local(i))
            } else {
                StatementKind::StorageDead(Local(i))
            }));
            if i <= 1 {
                bad(&b, &tcx, "storage marker");
            } else {
                good(&b, &tcx);
            }
        }
    }
}

#[test]
fn analysis_statements_rejected_in_all_runtime_phases() {
    let tcx = Tcx::new();
    for kind in [
        fake_read(FakeReadCause::ForMatchGuard, local(1)),
        StatementKind::AscribeUserType(
            local(1),
            fixture::with(|a| a.alloc(UserTypeProjection { base: UserTypeAnnotationIndex(0), projection: vec![] })),
            Variance::Covariant,
        ),
    ] {
        let mut b = body(&tcx);
        b.basic_blocks[0].statements.push(stmt(kind));
        good(&b, &tcx);
        b.phase = MirPhase::Analysis(AnalysisPhase::Initial);
        good(&b, &tcx);
        for phase in [RuntimePhase::Initial, RuntimePhase::PostCleanup, RuntimePhase::Optimized] {
            b.phase = MirPhase::Runtime(phase);
            bad(&b, &tcx, "analysis statement");
        }
    }
}

#[test]
fn place_mention_validated_in_all_runtime_phases() {
    let tcx = Tcx::new();
    for phase in [RuntimePhase::Initial, RuntimePhase::PostCleanup, RuntimePhase::Optimized] {
        let mut b = body(&tcx);
        b.phase = MirPhase::Runtime(phase);
        *b.local_decls.ty_mut(Local(1)) = tcx.tys.usize_;
        *b.local_decls.ty_mut(Local(2)) = tcx.tys.intern(TyKind::Array(tcx.tys.i32_, tcx.tys.const_usize(4)));
        let p = fixture::project(local(2), PlaceElem::Index(Local(1)));
        b.basic_blocks[0].statements.push(stmt(StatementKind::PlaceMention(p)));
        good(&b, &tcx);
        let p = fixture::project(local(2), PlaceElem::Index(Local(10)));
        b.basic_blocks[0].statements[0] = stmt(StatementKind::PlaceMention(p));
        bad(&b, &tcx, "local is out of range");
    }
}

#[test]
fn false_edges_phase_rules() {
    let tcx = Tcx::new();
    for kind in [
        TerminatorKind::FalseEdge { real_target: BasicBlock(1), imaginary_target: BasicBlock(1) },
        TerminatorKind::FalseUnwind { real_target: BasicBlock(1), unwind: UnwindAction::Continue },
    ] {
        let mut b = body(&tcx);
        term(&mut b, kind);
        good(&b, &tcx);
        for phase in [RuntimePhase::Initial, RuntimePhase::PostCleanup, RuntimePhase::Optimized] {
            b.phase = MirPhase::Runtime(phase);
            bad(&b, &tcx, "false edge");
        }
    }
}

#[test]
fn two_phase_and_fake_borrows() {
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    for kind in [
        BorrowKind::Shared,
        BorrowKind::Mut { kind: MutBorrowKind::TwoPhaseBorrow },
        BorrowKind::Mut { kind: MutBorrowKind::ClosureCapture },
        BorrowKind::Fake(FakeBorrowKind::Deep),
        BorrowKind::Fake(FakeBorrowKind::Shallow),
    ] {
        *b.local_decls.ty_mut(Local(2)) = tcx.tys.intern(TyKind::Ref(matches!(kind, BorrowKind::Mut { .. }), tcx.tys.i32_, crate::types::RegionId::ERASED));
        b.phase = MirPhase::Built;
        b.basic_blocks[0].statements = vec![stmt(assign_kind(local(2), Rvalue::Ref(Region(0), kind, local(1))))];
        good(&b, &tcx);
        b.phase = MirPhase::Runtime(RuntimePhase::Initial);
        if matches!(kind, BorrowKind::Fake(_)) {
            bad(&b, &tcx, "fake borrow");
        } else {
            good(&b, &tcx);
        }
    }
}

#[test]
fn yield_and_coroutine_drop_phase_rules() {
    let tcx = Tcx::new();
    for kind in [
        yield_to(copy(1), BasicBlock(1), local(2), Some(BasicBlock(1))),
        TerminatorKind::CoroutineDrop,
    ] {
        let mut b = body(&tcx);
        term(&mut b, kind);
        bad(&b, &tcx, "outside coroutine");
        b.coroutine = Some(CoroutineInfo { yield_ty: tcx.tys.i32_, resume_ty: tcx.tys.i32_, kind: CoroutineKind::Coroutine(Movability::Movable) });
        good(&b, &tcx);
        for phase in [RuntimePhase::Initial, RuntimePhase::PostCleanup, RuntimePhase::Optimized] {
            b.phase = MirPhase::Runtime(phase);
            bad(&b, &tcx, "after coroutine lowering");
        }
    }
}

#[test]
fn primitive_assignment_types() {
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    for ty in [tcx.tys.i32_, tcx.tys.bool_, tcx.tys.char_, tcx.tys.f64_] {
        *b.local_decls.ty_mut(Local(2)) = ty;
        *b.local_decls.ty_mut(Local(1)) = ty;
        b.basic_blocks[0].statements = vec![stmt(assign_kind(local(2), Rvalue::Use(copy(1))))];
        good(&b, &tcx);
        *b.local_decls.ty_mut(Local(2)) = if ty == tcx.tys.i32_ { tcx.tys.bool_ } else { tcx.tys.i32_ };
        bad(&b, &tcx, "incompatible primitive");
    }
    *b.local_decls.ty_mut(Local(1)) = tcx.tys.i32_;
    *b.local_decls.ty_mut(Local(2)) = tcx.tys.bool_;
    b.basic_blocks[0].statements = vec![stmt(assign_kind(local(2), Rvalue::BinaryOp(BinOp::Eq, (copy(1), copy(1)))))];
    good(&b, &tcx);
    *b.local_decls.ty_mut(Local(2)) = tcx.tys.i32_;
    bad(&b, &tcx, "incompatible primitive");
    b.basic_blocks[0].statements = vec![stmt(assign_kind(local(2), Rvalue::Cast(CastKind::IntToInt, copy(1), tcx.tys.i32_)))];
    good(&b, &tcx);
}

#[test]
fn constants_and_allocation_provenance() {
    let sess = &std::sync::Arc::new(crate::Session::default());
    let tcx = Tcx::new();
    let mut allocations = AllocMap::default();
    let id =
        allocations.insert(Allocation { init_mask: vec![true; 16], deallocated: false, provenance_fragments: Vec::new(), bytes: vec![0; 16], align: 8, provenance: vec![(8, CtfeProvenance::new(AllocId(0)))], mutability: Mutability::Not });
    assert_eq!(allocations.get(id).unwrap().provenance, vec![(8, CtfeProvenance::new(id))]);
    assert!(allocations.get(AllocId(1)).is_none());
    let ptr = tcx.tys.intern(TyKind::Ptr(false, tcx.tys.u8_));
    let slice = tcx.tys.intern(TyKind::Slice(tcx.tys.u8_));
    let slice_ref = tcx.tys.intern(TyKind::Ref(false, slice, crate::types::RegionId::ERASED));
    let wide = tcx.tys.prim(crate::program::Prim::U128);
    let values = [
        (ConstValue::Scalar(Scalar::int(u128::MAX, 16)), wide),
        (ConstValue::Scalar(Scalar::Ptr { provenance: CtfeProvenance::new(id), offset: 8 }), ptr),
        (ConstValue::ZeroSized, tcx.tys.unit),
        (ConstValue::Slice { alloc: id, meta: 16 }, slice_ref),
        (ConstValue::Indirect { alloc: id, offset: 4 }, tcx.tys.i32_),
    ];
    let mut b = body(&tcx);
    b.allocs = allocations;
    for (value, ty) in values {
        let target = Local(b.local_decls.len() as u32);
        let mut decl = b.local_decls.clone_decl(Local(2));
        decl.ty = ty;
        b.local_decls.push(decl);
        b.basic_blocks[0].statements.push(stmt(assign_kind(Place::local(target), Rvalue::Use(val(ty, value)))));
    }
    good(&b, &tcx);
    let dump = pretty::print_body(&Program::new(sess), &tcx, "constants", &fixture::refreshed(&b));
    for text in ["0xffffffffffffffffffffffffffffffff:16B", "alloc0+8", "zst", "slice(alloc0, 16)", "indirect(alloc0+4)"] {
        assert!(dump.contains(text), "{dump}");
    }
}

#[test]
fn promoted_body_has_independent_indices() {
    let sess = &std::sync::Arc::new(crate::Session::default());
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    let mut promoted = body(&tcx);
    promoted.source.kind = BodyKind::Promoted(DefId(0), PromotedId(0));
    promoted.arg_count = 0;
    promoted.local_decls.truncate(1);
    b.promoted.push(promoted);
    b.basic_blocks[0].statements.push(stmt(assign_kind(
        local(2),
        Rvalue::Use(fixture::with(|a| a.constant(ConstOperand {
            span: Span::default(),
            user_ty: Some(UserTypeAnnotationIndex(0)),
            const_: Const::Unevaluated { def: DefId(0), args: tcx.tys.mk_list(&[crate::consts::GenericArg::Type(tcx.tys.i32_)]), promoted: Some(PromotedId(0)), ty: tcx.tys.i32_ },
        }))),
    )));
    good(&b, &tcx);
    let dump = pretty::print_body(&Program::new(sess), &tcx, "promotions", &fixture::refreshed(&b));
    assert!(dump.contains("const def#0::<i32>::promoted[0]"));
    assert!(dump.contains("fn promotions::promoted[0]() -> i32"));
    b.promoted[0].basic_blocks[0].statements.push(stmt(StatementKind::PlaceMention(local(1))));
    let errors = validate::validate(&fixture::refreshed(&b), &tcx);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].promoted, vec![PromotedId(0)]);
    assert_eq!(errors[0].bb, Some(BasicBlock(0)));
    assert_eq!(errors[0].statement_index, Some(0));
}

#[test]
fn body_metadata_rules() {
    let tcx = Tcx::new();
    let base = body(&tcx);
    good(&base, &tcx);
    let mut b = base.clone();
    b.basic_blocks.clear();
    bad(&b, &tcx, "no entry");
    let mut b = base.clone();
    b.basic_blocks[0].is_cleanup = true;
    bad(&b, &tcx, "entry block");
    let mut b = base.clone();
    b.local_decls.clear();
    bad(&b, &tcx, "no return local");
    let mut b = base.clone();
    b.arg_count = 4;
    bad(&b, &tcx, "argument count");
    let mut b = base.clone();
    b.local_decls.set_kind(Local(1), LocalKind::Temp);
    bad(&b, &tcx, "local kind");
    let mut b = base.clone();
    b.spread_arg = Some(Local(1));
    good(&b, &tcx);
    b.spread_arg = Some(Local(0));
    bad(&b, &tcx, "spread argument");
    let mut b = base.clone();
    b.source_scopes.clear();
    bad(&b, &tcx, "no source scope");
    let mut b = base.clone();
    b.source_scopes.push(SourceScopeData { span: Span::default(), parent_scope: Some(SourceScope(0)) });
    good(&b, &tcx);
    b.source_scopes[0].parent_scope = Some(SourceScope(1));
    bad(&b, &tcx, "scope cycle");
    b.source_scopes[0].parent_scope = Some(SourceScope(8));
    bad(&b, &tcx, "parent is out of range");
    let mut b = base.clone();
    b.local_decls.source_info_mut(Local(0)).scope = SourceScope(8);
    bad(&b, &tcx, "scope is out of range");
    let mut b = base.clone();
    *b.local_decls.ty_mut(Local(0)) = TyId(u32::MAX);
    bad(&b, &tcx, "type is out of range");
    let mut b = base.clone();
    b.local_decls.push_user_ty(Local(0), UserTypeProjection { base: UserTypeAnnotationIndex(0), projection: vec![] });
    good(&b, &tcx);
    b.user_type_annotations.clear();
    bad(&b, &tcx, "user type annotation");
}

#[test]
fn call_spans_and_unsupported_asm() {
    let tcx = Tcx::new();
    let b = cleanup_body(&tcx);
    good(&b, &tcx);
    let TerminatorKind::Call(id) = b.basic_blocks[0].terminator.as_ref().unwrap().kind else { unreachable!() };
    fixture::with(|a| a[id].arg_spans = a.spans([Span::default(); 2]));
    bad(&b, &tcx, "argument span count");
    let mut b = cleanup_body(&tcx);
    let TerminatorKind::Call(id) = b.basic_blocks[0].terminator.as_ref().unwrap().kind else { unreachable!() };
    let second = call(&tcx, UnwindAction::Cleanup(BasicBlock(2)));
    b.basic_blocks[1].terminator.as_mut().unwrap().kind = second;
    good(&b, &tcx);
    let TerminatorKind::Call(second) = second else { unreachable!() };
    fixture::with(|a| a[second].arg_spans = a[id].arg_spans);
    bad(&b, &tcx, "MIR run has two owners");
    term(&mut b, TerminatorKind::InlineAsm(InlineAsmUnsupported));
    bad(&b, &tcx, "assembly is unsupported");
}

#[test]
fn printer_golden() {
    let sess = &std::sync::Arc::new(crate::Session::default());
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    b.local_decls.truncate(3);
    b.basic_blocks.truncate(1);
    b.user_type_annotations.clear();
    b.basic_blocks[0].statements = vec![
        stmt(StatementKind::StorageLive(Local(2))),
        stmt(assign_kind(local(2), Rvalue::BinaryOp(BinOp::Add, (copy(1), integer(tcx.tys.i32_))))),
        stmt(assign_kind(local(0), Rvalue::Use(Operand::Move(local(2))))),
    ];
    let expected = "fn add_one(_1: i32) -> i32 {\n    let mut _0: i32;\n    let mut _2: i32;\n\n    bb0: {\n        StorageLive(_2);\n        _2 = Add(copy _1, const 0x1:4B: i32);\n        _0 = move _2;\n        return;\n    }\n}\n";
    let prog = Program::new(sess);
    assert_eq!(pretty::print_body(&prog, &tcx, "add_one", &fixture::refreshed(&b)), expected);
    assert_eq!(pretty::print_body(&prog, &tcx, "add_one", &fixture::refreshed(&b)), expected);
}

#[test]
fn visitors_preserve_place_contexts_and_rewrite_nested_data() {
    struct ReadVisitor {
        locals: Vec<(Local, PlaceContext)>,
        tys: usize,
        regions: usize,
        allocs: usize,
    }
    impl Visitor for ReadVisitor {
        fn visit_local(&mut self, l: &Local, c: PlaceContext, _: Location) {
            self.locals.push((*l, c));
        }
        fn visit_ty(&mut self, _: &TyId) {
            self.tys += 1;
        }
        fn visit_region(&mut self, _: &Region) {
            self.regions += 1;
        }
        fn visit_alloc_id(&mut self, _: &AllocId) {
            self.allocs += 1;
        }
    }
    struct Rewrite;
    impl MutVisitor for Rewrite {
        fn visit_local(&mut self, l: &mut Local, _: PlaceContext, _: Location) {
            if l.0 != 0 {
                l.0 += 10;
            }
        }
        fn visit_region(&mut self, r: &mut Region) {
            r.0 += 1;
        }
        fn visit_alloc_id(&mut self, a: &mut AllocId) {
            a.0 += 1;
        }
        fn visit_target(&mut self, target: &mut BasicBlock, _: bool, _: Location) {
            target.0 += 5;
        }
    }
    let tcx = Tcx::new();
    let mut b = cleanup_body(&tcx);
    let place = fixture::place(Local(1), &[PlaceElem::Index(Local(2)), PlaceElem::Field(FieldIdx(0), tcx.tys.i32_)]);
    b.basic_blocks[0].statements.push(stmt(assign_kind(
        local(2),
        Rvalue::Ref(Region(0), BorrowKind::Mut { kind: MutBorrowKind::TwoPhaseBorrow }, place.clone()),
    )));
    b.basic_blocks[0]
        .statements
        .push(stmt(assign_kind(local(2), Rvalue::Use(val(tcx.tys.i32_, ConstValue::Slice { alloc: AllocId(0), meta: 4 })))));
    b.var_debug_info.push(VarDebugInfo { name: "x".into(), source_info: SourceInfo::default(), place });
    let mut b = fixture::refreshed(&b);
    let mut reader = ReadVisitor { locals: vec![], tys: 0, regions: 0, allocs: 0 };
    reader.visit_body(&b);
    assert!(reader.locals.contains(&(Local(2), PlaceContext::NonMutatingUse(R::Copy))));
    assert!(reader.locals.contains(&(Local(1), PlaceContext::MutatingUse(visit::MutatingUseContext::Projection))));
    assert!(reader.locals.contains(&(Local(2), PlaceContext::NonUse(visit::NonUseContext::VarDebugInfo))));
    assert!(reader.locals.contains(&(Local(0), PlaceContext::NonMutatingUse(R::Move))));
    assert_eq!((reader.regions, reader.allocs), (1, 1));
    assert!(reader.tys >= 7);
    Rewrite.visit_body(&mut b);
    let mut reader = ReadVisitor { locals: vec![], tys: 0, regions: 0, allocs: 0 };
    reader.visit_body(&b);
    assert!(reader.locals.iter().all(|(local, _)| local.0 == 0 || local.0 >= 10));
    match b.basic_blocks[0].statements[0].kind.as_assign(&b.arena) {
        Some((_, Rvalue::Ref(region, _, _))) => assert_eq!(*region, Region(1)),
        _ => panic!(),
    }
    let call = b.basic_blocks[0].terminator.as_ref().unwrap().kind.as_call(&b.arena).unwrap();
    assert_eq!(call.target, Some(BasicBlock(6)));
    assert_eq!(call.unwind, UnwindAction::Cleanup(BasicBlock(7)));
}

#[test]
fn visitor_finds_assert_payload_and_repeat_constant() {
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    term(
        &mut b,
        assert_to(AssertTerm {
            cond: val(tcx.tys.bool_, ConstValue::Scalar(Scalar::int(1, 1))),
            expected: true,
            msg: AssertKind::BoundsCheck { len: copy(1), index: copy(8) },
            target: BasicBlock(1),
            unwind: UnwindAction::Continue,
        }),
    );
    bad(&b, &tcx, "local is out of range");
    term(&mut b, TerminatorKind::Return);
    b.basic_blocks[0].statements.push(stmt(assign_kind(
        local(2),
        fixture::with(|a| a.repeat(copy(1), Const::Unevaluated { def: DefId(1), args: tcx.tys.mk_list(&[crate::consts::GenericArg::Type(TyId(u32::MAX >> 1))]), promoted: None, ty: tcx.tys.usize_ })),
    )));
    bad(&b, &tcx, "type is out of range");
}

#[test]
fn entry_block_has_no_predecessors() {
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    term(&mut b, TerminatorKind::Goto { target: BasicBlock(1) });
    good(&b, &tcx);
    term(&mut b, TerminatorKind::Goto { target: BasicBlock(0) });
    bad(&b, &tcx, "must not have predecessors");
}

#[test]
#[should_panic(expected = "MutVisitor changed return's implicit local")]
fn mutable_visitor_cannot_rename_return() {
    struct RenameReturn;
    impl MutVisitor for RenameReturn {
        fn visit_local(&mut self, local: &mut Local, _: PlaceContext, _: Location) {
            local.0 += 1;
        }
    }
    let tcx = Tcx::new();
    RenameReturn.visit_body(&mut body(&tcx));
}

#[test]
fn global_allocs_name_statics_and_functions() {
    let tcx = Tcx::new();
    let mut allocs = AllocMap::default();
    let a = allocs.static_alloc(DefId(7));
    assert_eq!(allocs.static_alloc(DefId(7)), a);
    let f = allocs.insert_function(DefId(8), vec![]);
    assert_ne!(a, f);
    assert!(allocs.get(a).is_none() && allocs.get(f).is_none());
    let ptr = |alloc, offset| Const::Val(ConstValue::Scalar(Scalar::Ptr { provenance: CtfeProvenance::new(alloc), offset }), tcx.tys.u8_);
    assert_eq!(ptr(a, 0).check_static_ptr(&allocs), Some(DefId(7)));
    assert_eq!(ptr(a, 1).check_static_ptr(&allocs), None);
    assert_eq!(ptr(f, 0).check_static_ptr(&allocs), None);
    assert_eq!(Const::Ty(tcx.tys.u8_, crate::consts::Const(0)).check_static_ptr(&allocs), None);
}

#[test]
fn local_decls_soa_sizes_and_flag_sync_invariants() {
    assert_eq!(std::mem::size_of::<LocalFlags>(), 1, "LocalFlags is one byte");
    assert!(std::mem::size_of::<LocalMeta>() <= 48, "LocalMeta stays at most 48 bytes");
    let tcx = Tcx::new();
    let (t, u) = (tcx.tys.i32_, tcx.tys.bool_);
    let si = |lo| SourceInfo { span: Span { file: 0, lo, hi: lo + 1 }, scope: SourceScope(0) };
    let user_ty = |i| UserTypeProjection { base: UserTypeAnnotationIndex(i), projection: vec![] };
    // Every column has one entry per local and each flag mirrors its decl.
    let check = |d: &LocalDecls, what: &str| {
        assert!(d.tys().len() == d.len() && d.flags.len() == d.len() && d.meta.len() == d.len(), "{what}: columns in lockstep");
        for i in 0..d.len() {
            let (l, decl) = (Local(i as u32), d.clone_decl(Local(i as u32)));
            let info = &decl.local_info;
            let expected = LocalFlags::new(decl.kind, decl.mutability, info, d.user_tys.iter().any(|(ul, _)| *ul == l));
            assert_eq!(d.flags(l), expected, "{what}: flags of _{i} mirror its decl");
            assert_eq!(d.is_user_variable(l), matches!(info, LocalInfo::User(_)), "{what}: _{i} user bit");
            assert_eq!(d.is_deref_temp(l), matches!(info, LocalInfo::DerefTemp), "{what}: _{i} deref-temp bit");
            assert_eq!(d.is_ref_to_static(l), matches!(info, LocalInfo::StaticRef { .. }), "{what}: _{i} static bit");
            assert_eq!(d.is_ref_to_thread_local(l), matches!(info, LocalInfo::StaticRef { is_thread_local: true, .. }), "{what}: _{i} thread-local bit");
            assert_eq!(d.has_user_ty(l), !decl.user_ty.is_empty(), "{what}: _{i} user-type bit");
        }
        assert!(d.user_tys.iter().all(|(l, _)| (l.0 as usize) < d.len()), "{what}: user types name live locals");
    };
    let mut d = LocalDecls::new();
    assert!(d.is_empty() && d.user_tys_empty());
    let ret = d.push(LocalDecl { ty: t, mutability: Mutability::Mut, user_ty: vec![], source_info: si(1), kind: LocalKind::Return, local_info: LocalInfo::Boring });
    let tmp = d.push_temp(u, si(2));
    let var = d.push(LocalDecl { ty: t, mutability: Mutability::Not, user_ty: vec![user_ty(0)], source_info: si(3), kind: LocalKind::UserVar,
        local_info: LocalInfo::user_var(BindingMode(ByRef::No, Mutability::Not), None, Span::default()) });
    assert_eq!((ret, tmp, var), (Local(0), Local(1), Local(2)), "push returns the new local");
    assert_eq!((d.ty(tmp), d.kind(tmp), d.mutability(tmp)), (u, LocalKind::Temp, Mutability::Mut), "push_temp is a mutable temp");
    assert_eq!(d.source_info(var), si(3));
    assert!(d.can_be_made_mutable(var) && d.is_nonref_binding(var) && !d.can_be_made_mutable(tmp), "binding queries");
    assert_eq!(d.user_tys_of(var).count(), 1);
    assert_eq!(d.user_tys_of(tmp).count(), 0);
    check(&d, "push");

    d.set_kind(tmp, LocalKind::Arg);
    d.set_mutability(tmp, Mutability::Not);
    assert_eq!((d.kind(tmp), d.mutability(tmp)), (LocalKind::Arg, Mutability::Not), "set_kind/set_mutability");
    check(&d, "set_kind/set_mutability");
    for info in [LocalInfo::DerefTemp, LocalInfo::StaticRef { def_id: DefId(1), is_thread_local: true },
        LocalInfo::User(BindingForm::RefForGuard(Local(0))), LocalInfo::Boring] {
        d.set_local_info(tmp, info);
        check(&d, "set_local_info");
    }
    assert!(d.set_var_binding_mut(var, |v| v.from_desugaring = true) && d.from_compiler_desugaring(var), "set_var_binding_mut edits in place");
    assert!(!d.set_var_binding_mut(tmp, |_| unreachable!()), "set_var_binding_mut skips other infos");

    d.push_user_ty(tmp, user_ty(1));
    d.push_user_ty(var, user_ty(2));
    assert_eq!(d.user_tys_of(var).map(|p| p.base.0).collect::<Vec<_>>(), [0, 2], "user types keep declaration order");
    check(&d, "push_user_ty");
    d.set_user_tys(var, vec![]);
    check(&d, "set_user_tys");
    d.clear_user_tys();
    assert!(d.user_tys_empty() && !d.has_user_ty(tmp));
    check(&d, "clear_user_tys");

    d.push_user_ty(var, user_ty(3));
    d.truncate(2);
    assert!(d.len() == 2 && d.user_tys_empty(), "truncate drops the user types of removed locals");
    check(&d, "truncate");

    d.replace(ret, LocalDecl { ty: u, mutability: Mutability::Not, user_ty: vec![user_ty(4)], source_info: si(9), kind: LocalKind::Return,
        local_info: LocalInfo::StaticRef { def_id: DefId(2), is_thread_local: false } });
    assert_eq!((d.ty(ret), d.source_info(ret), d.user_tys_of(ret).count()), (u, si(9), 1), "replace swaps every column");
    assert!(d.is_ref_to_static(ret) && !d.is_ref_to_thread_local(ret));
    check(&d, "replace");
}

#[test]
fn contract_extensions_validate_and_visit() {
    let sess = &std::sync::Arc::new(crate::Session::default());
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    b.local_decls.set_local_info(Local(2), LocalInfo::user_var(BindingMode(ByRef::No, Mutability::Not), None, Span::default()));
    assert!(b.local_decls.can_be_made_mutable(Local(2)) && b.local_decls.is_nonref_binding(Local(2)) && b.local_decls.is_user_variable(Local(2)));
    b.local_decls.set_local_info(Local(2), LocalInfo::user_var(BindingMode(ByRef::Yes(Mutability::Not), Mutability::Not), None, Span::default()));
    assert!(!b.local_decls.can_be_made_mutable(Local(2)) && !b.local_decls.is_nonref_binding(Local(2)));
    b.local_decls.set_local_info(Local(2), LocalInfo::User(BindingForm::RefForGuard(Local(1))));
    assert!(b.local_decls.is_ref_for_guard(Local(2)));
    b.local_decls.set_local_info(Local(2), LocalInfo::StaticRef { def_id: DefId(1), is_thread_local: true });
    assert!(b.local_decls.is_ref_to_static(Local(2)) && b.local_decls.is_ref_to_thread_local(Local(2)));
    b.local_decls.set_local_info(Local(2), LocalInfo::Boring);
    // The hint is a lint-only statement and visits its place as a non-use.
    b.basic_blocks[0].statements = vec![stmt(StatementKind::BackwardIncompatibleDropHint { place: local(2), reason: BackwardIncompatibleDropReason::Edition2024 })];
    good(&b, &tcx);
    let dump = pretty::print_body(&Program::new(sess), &tcx, "f", &fixture::refreshed(&b));
    assert!(dump.contains("BackwardIncompatibleDropHint(_2, Edition2024)"), "{dump}");
    struct Contexts(Vec<PlaceContext>);
    impl visit::Visitor for Contexts {
        fn visit_local(&mut self, _: &Local, context: PlaceContext, _: Location) { self.0.push(context); }
    }
    let mut contexts = Contexts(Vec::new());
    visit::Visitor::visit_body(&mut contexts, &b);
    assert!(contexts.0.contains(&PlaceContext::NonUse(visit::NonUseContext::BackwardIncompatibleDropHint)));
    // Upvars belong to closure bodies, and name their types.
    let upvar = CapturedPlace {
        name: "x".into(), var: 3, root_ty: tcx.tys.i32_, projection: Vec::new(), ty: tcx.tys.i32_,
        capture: UpvarCapture::ByRef(UpvarBorrowKind::Mutable), mutability: Mutability::Mut, path_span: Span::default(), kind_span: Span::default(),
    };
    assert!(upvar.is_by_ref());
    b.upvars.push(upvar);
    bad(&b, &tcx, "upvars outside a closure body");
    b.source.kind = BodyKind::Closure(0);
    good(&b, &tcx);
    let dump = pretty::print_body(&Program::new(sess), &tcx, "f", &fixture::refreshed(&b));
    assert!(dump.contains("upvar#0: x ByRef(Mutable)"), "{dump}");
    // Unevaluated constants carry their type; a type-system constant takes the valtree's own.
    let unevaluated = Const::Unevaluated { def: DefId(1), args: List::EMPTY, promoted: None, ty: tcx.tys.bool_ };
    assert_eq!(unevaluated.ty(&tcx.tys), tcx.tys.bool_);
    assert_eq!(Const::Ty(tcx.tys.u8_, tcx.tys.const_usize(3)).ty(&tcx.tys), tcx.tys.usize_);
}

#[test]
fn canonical_user_type_identity() {
    use crate::types::user_type::{UserArgs, UserType, UserTypeKind};
    let tcx = Tcx::new();
    let canon = |kind| crate::next_solver::canonical::Canonical { value: UserType::new(kind), max_universe: crate::types::UniverseIndex::ROOT, var_kinds: crate::types::List::EMPTY };
    let bound = |i| tcx.tys.intern(TyKind::Bound(0, crate::types::BoundTy { var: crate::types::BoundVar(i), kind: crate::types::BoundTyKind::Anon }));
    let identity = canon(UserTypeKind::TypeOf(DefId(1), UserArgs { args: vec![crate::consts::GenericArg::Type(bound(0)), crate::consts::GenericArg::Type(bound(1))], user_self_ty: None }));
    assert!(identity.is_identity(&tcx.tys));
    let swapped = canon(UserTypeKind::TypeOf(DefId(1), UserArgs { args: vec![crate::consts::GenericArg::Type(bound(1)), crate::consts::GenericArg::Type(bound(0))], user_self_ty: None }));
    assert!(!swapped.is_identity(&tcx.tys));
    assert!(!canon(UserTypeKind::Ty(tcx.tys.i32_)).is_identity(&tcx.tys));
}

#[test]
fn pattern_positions_are_exact_for_any_array_length() {
    const HALF: u64 = 1 << 31;
    for (pos, end) in [(0, 0), (3, 4), (HALF - 1, u64::MAX), (u64::MAX - 1, u64::MAX), (u64::MAX, u64::MAX), (u64::MAX - HALF + 1, u64::MAX), (HALF, HALF)] {
        assert_eq!(ElemPos::new(pos, end).unwrap().get(end), pos, "{pos} of {end}");
    }
    // No pattern reaches the middle of such an array: refused, never truncated.
    for (pos, end) in [(HALF, u64::MAX), (u64::MAX - HALF, u64::MAX), (HALF + 1, HALF)] {
        assert_eq!(ElemPos::new(pos, end), None, "{pos} of {end}");
        assert_eq!(PlaceElem::try_constant_index(pos, end, false), None);
        assert_eq!(PlaceElem::try_subslice(pos, end, false), None);
    }
}

#[test]
fn shared_constants_are_rewritten_once_per_use() {
    struct Shift;
    impl MutVisitor for Shift {
        fn visit_alloc_id(&mut self, a: &mut AllocId) {
            a.0 += 1;
        }
    }
    let tcx = Tcx::new();
    let shared = val(tcx.tys.i32_, ConstValue::Slice { alloc: AllocId(0), meta: 4 });
    let mut b = body(&tcx);
    b.arena = fixture::arena();
    for _ in 0..2 {
        let kind = b.arena.assign(local(2), Rvalue::Use(shared));
        b.basic_blocks[0].statements.push(stmt(kind));
    }
    Shift.visit_body(&mut b);
    let alloc = |b: &Body, op: Operand| match op {
        Operand::Constant(id) => match b.arena[id].const_ {
            Const::Val(ConstValue::Slice { alloc, .. }, _) => alloc,
            _ => panic!(),
        },
        _ => panic!(),
    };
    for s in &b.basic_blocks[0].statements {
        let Some((_, &Rvalue::Use(op))) = s.kind.as_assign(&b.arena) else { panic!() };
        assert_eq!(alloc(&b, op), AllocId(1));
    }
    assert_eq!(alloc(&b, shared), AllocId(0), "a holder of the old constant still sees it");
}

#[test]
fn edited_nodes_have_one_owner_and_duplicates_their_own() {
    let tcx = Tcx::new();
    let mut b = body(&tcx);
    let pair = tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[tcx.tys.i32_, tcx.tys.i32_])));
    *b.local_decls.ty_mut(Local(2)) = pair;
    let rvalue = fixture::with(|a| a.aggregate(AggregateKind::Tuple, [copy(1), copy(3)]));
    let first = assign_kind(local(2), rvalue);
    b.basic_blocks[0].statements = vec![stmt(first), stmt(first)];
    bad(&b, &tcx, "MIR node has two owners");
    b.basic_blocks[0].statements[1] = stmt(assign_kind(local(2), rvalue));
    bad(&b, &tcx, "MIR run has two owners");
    let duplicate = fixture::with(|a| a.duplicate_rvalue(rvalue));
    b.basic_blocks[0].statements[1] = stmt(assign_kind(local(2), duplicate));
    good(&b, &tcx);
    let (Rvalue::Aggregate(_, ops), Rvalue::Aggregate(_, copies)) = (rvalue, duplicate) else { panic!() };
    let arena = fixture::arena();
    assert_eq!(format!("{:?}", &arena[ops]), format!("{:?}", &arena[copies]));
}
