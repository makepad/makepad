//! Plain visitors following rustc_middle/src/mir/visit.rs:80,333,1120,1323.
//! Both visitors walk nested operands, projection indices, metadata and promoted bodies.
use super::*;
use crate::consts::GenericArg;
use crate::types::List;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonMutatingUseContext {
    Inspect,
    Copy,
    Move,
    SharedBorrow,
    FakeBorrow,
    RawBorrow,
    PlaceMention,
    Projection,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutatingUseContext {
    Store,
    SetDiscriminant,
    AsmOutput,
    Call,
    Yield,
    Drop,
    Borrow,
    RawBorrow,
    Projection,
    Retag,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonUseContext {
    StorageLive,
    StorageDead,
    AscribeUserTy(Variance),
    VarDebugInfo,
    /// rustc_middle/src/mir/visit.rs:1380.
    BackwardIncompatibleDropHint,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceContext {
    NonMutatingUse(NonMutatingUseContext),
    MutatingUse(MutatingUseContext),
    NonUse(NonUseContext),
}
use MutatingUseContext as W;
use NonMutatingUseContext as R;
use NonUseContext as N;
use PlaceContext::{MutatingUse as Write, NonMutatingUse as Read, NonUse as Non};
impl PlaceContext {
    pub fn is_use(self) -> bool {
        !matches!(self, Non(_))
    }
    pub fn is_mutating_use(self) -> bool {
        matches!(self, Write(_))
    }
    pub fn is_drop(self) -> bool {
        self == Write(W::Drop)
    }
    pub fn is_borrow(self) -> bool {
        matches!(self, Read(R::SharedBorrow) | Write(W::Borrow))
    }
}

pub trait Visitor {
    fn visit_body(&mut self, body: &Body) {
        self.super_body(body);
    }
    fn super_body(&mut self, body: &Body) {
        self.visit_def(&body.source.owner);
        match &body.source.kind {
            BodyKind::Promoted(parent, _) => self.visit_def(parent),
            BodyKind::Shim(ShimKind::DropGlue(ty) | ShimKind::Clone(ty)) => self.visit_ty(ty),
            _ => {}
        }
        for i in 0..body.local_decls.len() {
            self.visit_local_decl(&body.arena.projs, Local(i as u32), &body.local_decls);
        }
        for scope in &body.source_scopes {
            self.visit_span(&scope.span);
            if let Some(parent) = &scope.parent_scope {
                self.visit_source_scope(parent);
            }
        }
        for annotation in &body.user_type_annotations {
            self.visit_user_type_annotation(annotation);
        }
        for upvar in &body.upvars {
            self.visit_captured_place(upvar);
        }
        for debug in &body.var_debug_info {
            self.visit_source_info(&debug.source_info);
            self.visit_place(&body.arena.projs, &debug.place, Non(N::VarDebugInfo), Location::default());
        }
        if let Some(local) = &body.spread_arg {
            self.visit_local(local, Non(N::VarDebugInfo), Location::default());
        }
        if let Some(coro) = &body.coroutine {
            self.visit_ty(&coro.yield_ty);
            self.visit_ty(&coro.resume_ty);
        }
        for (i, block) in body.basic_blocks.iter().enumerate() {
            self.visit_basic_block_data(&body.arena, BasicBlock(i as u32), block);
        }
        for promoted in &body.promoted {
            self.visit_body(promoted);
        }
    }
    /// Visits `local`'s declaration in place: its type, source info, user types and local info.
    fn visit_local_decl(&mut self, projs: &ProjTable, local: Local, decls: &LocalDecls) {
        self.visit_ty(&decls.tys[local.0 as usize]);
        let meta = decls.meta(local);
        self.visit_source_info(&meta.source_info);
        for user in decls.user_tys_of(local) {
            self.visit_user_type_projection(user, Location::default());
        }
        self.visit_local_info(projs, &meta.local_info);
    }
    fn visit_local_info(&mut self, projs: &ProjTable, info: &LocalInfo) {
        match info {
            LocalInfo::User(BindingForm::Var(var)) => {
                let VarBindingForm { opt_match_place, opt_ty_info, pat_span, introductions, .. } = &**var;
                if let Some((place, span)) = opt_match_place {
                    if let Some(place) = place {
                        self.visit_place(projs, place, Non(N::VarDebugInfo), Location::default());
                    }
                    self.visit_span(span);
                }
                if let Some(span) = opt_ty_info {
                    self.visit_span(span);
                }
                self.visit_span(pat_span);
                for introduction in introductions {
                    self.visit_span(&introduction.span);
                }
            }
            LocalInfo::User(BindingForm::RefForGuard(local)) => self.visit_local(local, Non(N::VarDebugInfo), Location::default()),
            LocalInfo::User(BindingForm::ImplicitSelf(_)) => {}
            LocalInfo::StaticRef { def_id, .. } | LocalInfo::ConstRef { def_id } => self.visit_def(def_id),
            LocalInfo::BlockTailTemp(info) => self.visit_span(&info.span),
            LocalInfo::AggregateTemp | LocalInfo::IfThenRescopeTemp { .. } | LocalInfo::DerefTemp | LocalInfo::FakeBorrow | LocalInfo::Boring => {}
        }
    }
    fn visit_basic_block_data(&mut self, arena: &MirArena, bb: BasicBlock, data: &BasicBlockData) {
        for (i, statement) in data.statements.iter().enumerate() {
            self.visit_statement(arena, statement, Location { block: bb, statement_index: i });
        }
        if let Some(term) = &data.terminator {
            self.visit_terminator(arena, term, Location { block: bb, statement_index: data.statements.len() });
        }
    }
    fn visit_statement(&mut self, arena: &MirArena, statement: &Statement, at: Location) {
        self.super_statement(arena, statement, at);
    }
    fn super_statement(&mut self, arena: &MirArena, statement: &Statement, at: Location) {
        self.visit_source_info(&statement.source_info);
        match &statement.kind {
            StatementKind::Assign(place, rv) => {
                self.visit_place(&arena.projs, place, Write(W::Store), at);
                self.visit_rvalue(arena, &arena[*rv], at);
            }
            StatementKind::FakeRead(read) => self.visit_place(&arena.projs, &arena[*read].place, Read(R::Inspect), at),
            StatementKind::SetDiscriminant { place, .. } => self.visit_place(&arena.projs, place, Write(W::SetDiscriminant), at),
            StatementKind::StorageLive(local) => self.visit_local(local, Non(N::StorageLive), at),
            StatementKind::StorageDead(local) => self.visit_local(local, Non(N::StorageDead), at),
            StatementKind::PlaceMention(place) => self.visit_place(&arena.projs, place, Read(R::PlaceMention), at),
            StatementKind::AscribeUserType(place, user, variance) => {
                self.visit_place(&arena.projs, place, Non(N::AscribeUserTy(*variance)), at);
                self.visit_user_type_projection(&arena[*user], at);
            }
            StatementKind::Intrinsic(NonDivergingIntrinsic::Assume(op)) => self.visit_operand(arena, op, at),
            StatementKind::Intrinsic(NonDivergingIntrinsic::CopyNonOverlapping(copy)) => {
                let CopyNonOverlapping { src, dst, count } = &arena[*copy];
                self.visit_operand(arena, src, at);
                self.visit_operand(arena, dst, at);
                self.visit_operand(arena, count, at);
            }
            StatementKind::BackwardIncompatibleDropHint { place, .. } => self.visit_place(&arena.projs, place, Non(N::BackwardIncompatibleDropHint), at),
            StatementKind::ConstEvalCounter | StatementKind::Nop => {}
        }
    }
    fn visit_terminator(&mut self, arena: &MirArena, term: &Terminator, at: Location) {
        self.super_terminator(arena, term, at);
    }
    fn super_terminator(&mut self, arena: &MirArena, term: &Terminator, at: Location) {
        self.visit_source_info(&term.source_info);
        match &term.kind {
            TerminatorKind::Goto { target } => self.visit_target(target, false, at),
            TerminatorKind::SwitchInt { discr, targets } => {
                self.visit_operand(arena, discr, at);
                let targets = &arena[*targets];
                for target in &arena[targets.targets] {
                    self.visit_target(target, false, at);
                }
                self.visit_target(&targets.otherwise, false, at);
            }
            TerminatorKind::Drop(id) => {
                let DropTerm { place, target, unwind, .. } = &arena[*id];
                self.visit_place(&arena.projs, place, Write(W::Drop), at);
                self.visit_target(target, false, at);
                self.visit_unwind(unwind, at);
            }
            TerminatorKind::Call(id) => {
                let CallTerm { func, args, destination, target, unwind, fn_span, arg_spans, .. } = &arena[*id];
                self.visit_operand(arena, func, at);
                for arg in &arena[*args] {
                    self.visit_operand(arena, arg, at);
                }
                self.visit_place(&arena.projs, destination, Write(W::Call), at);
                if let Some(target) = target {
                    self.visit_target(target, false, at);
                }
                self.visit_unwind(unwind, at);
                self.visit_span(fn_span);
                for span in &arena[*arg_spans] {
                    self.visit_span(span);
                }
            }
            TerminatorKind::TailCall(id) => {
                let TailCallTerm { func, args, fn_span, arg_spans } = &arena[*id];
                self.visit_operand(arena, func, at);
                for arg in &arena[*args] {
                    self.visit_operand(arena, arg, at);
                }
                self.visit_span(fn_span);
                for span in &arena[*arg_spans] {
                    self.visit_span(span);
                }
            }
            TerminatorKind::Assert(id) => {
                let AssertTerm { cond, msg, target, unwind, .. } = &arena[*id];
                self.visit_operand(arena, cond, at);
                self.visit_assert(arena, msg, at);
                self.visit_target(target, false, at);
                self.visit_unwind(unwind, at);
            }
            TerminatorKind::Yield(id) => {
                let YieldTerm { value, resume, resume_arg, drop } = &arena[*id];
                self.visit_operand(arena, value, at);
                self.visit_place(&arena.projs, resume_arg, Write(W::Yield), at);
                self.visit_target(resume, false, at);
                if let Some(target) = drop {
                    self.visit_target(target, false, at);
                }
            }
            TerminatorKind::FalseEdge { real_target, imaginary_target } => {
                self.visit_target(real_target, false, at);
                self.visit_target(imaginary_target, false, at);
            }
            TerminatorKind::FalseUnwind { real_target, unwind } => {
                self.visit_target(real_target, false, at);
                self.visit_unwind(unwind, at);
            }
            TerminatorKind::Return => self.visit_local(&Local(0), Read(R::Move), at),
            TerminatorKind::UnwindResume
            | TerminatorKind::UnwindTerminate(_)
            | TerminatorKind::Unreachable
            | TerminatorKind::CoroutineDrop
            | TerminatorKind::InlineAsm(_) => {}
        }
    }
    fn visit_rvalue(&mut self, arena: &MirArena, rv: &Rvalue, at: Location) {
        self.super_rvalue(arena, rv, at);
    }
    fn super_rvalue(&mut self, arena: &MirArena, rv: &Rvalue, at: Location) {
        match rv {
            Rvalue::Use(op) | Rvalue::UnaryOp(_, op) => self.visit_operand(arena, op, at),
            Rvalue::Repeat(op, len) => {
                self.visit_operand(arena, op, at);
                self.visit_const(&arena[*len], at);
            }
            Rvalue::Ref(region, kind, place) => {
                self.visit_region(region);
                let context = match kind {
                    BorrowKind::Shared => Read(R::SharedBorrow),
                    BorrowKind::Fake(_) => Read(R::FakeBorrow),
                    BorrowKind::Mut { .. } => Write(W::Borrow),
                };
                self.visit_place(&arena.projs, place, context, at);
            }
            Rvalue::RawPtr(kind, place) => {
                let context = match kind {
                    RawPtrKind::Const => Read(R::RawBorrow),
                    RawPtrKind::Mut => Write(W::RawBorrow),
                    RawPtrKind::FakeForPtrMetadata => Read(R::Inspect),
                };
                self.visit_place(&arena.projs, place, context, at)
            }
            Rvalue::Discriminant(place) => self.visit_place(&arena.projs, place, Read(R::Inspect), at),
            Rvalue::CopyForDeref(place) => self.visit_place(&arena.projs, place, Read(R::Inspect), at),
            Rvalue::Cast(_, op, ty) => {
                self.visit_operand(arena, op, at);
                self.visit_ty(ty);
            }
            Rvalue::BinaryOp(_, ops) => {
                self.visit_operand(arena, &ops.0, at);
                self.visit_operand(arena, &ops.1, at);
            }
            Rvalue::ThreadLocalRef(def) => self.visit_def(def),
            Rvalue::Aggregate(kind, ops) => {
                self.visit_aggregate_kind(&arena[*kind]);
                for op in &arena[*ops] {
                    self.visit_operand(arena, op, at);
                }
            }
        }
    }
    /// Interned arguments: a visitor that looks into them resolves the list itself.
    fn visit_args(&mut self, _args: &List<GenericArg>) {}
    fn visit_type_const(&mut self, _ct: &crate::consts::Const) {}
    fn visit_aggregate_kind(&mut self, kind: &AggregateKind) {
        match kind {
            AggregateKind::Array(ty) | AggregateKind::RawPtr(ty, _) => self.visit_ty(ty),
            AggregateKind::Adt(def, _, args, user, _) => {
                self.visit_def(def);
                self.visit_args(args);
                if let Some(user) = user {
                    self.visit_user_type_index(user);
                }
            }
            AggregateKind::Closure(_, args) | AggregateKind::Coroutine(_, args) | AggregateKind::CoroutineClosure(_, args) => self.visit_args(args),
            AggregateKind::Tuple => {}
        }
    }
    fn visit_operand(&mut self, arena: &MirArena, op: &Operand, at: Location) {
        self.super_operand(arena, op, at);
    }
    fn super_operand(&mut self, arena: &MirArena, op: &Operand, at: Location) {
        match op {
            Operand::Copy(place) => self.visit_place(&arena.projs, place, Read(R::Copy), at),
            Operand::Move(place) => self.visit_place(&arena.projs, place, Read(R::Move), at),
            Operand::RuntimeChecks(_) => {}
            Operand::Constant(c) => {
                let c = &arena[*c];
                self.visit_span(&c.span);
                if let Some(user) = &c.user_ty {
                    self.visit_user_type_index(user);
                }
                self.visit_const(&c.const_, at);
            }
        }
    }
    fn visit_const(&mut self, c: &Const, _at: Location) {
        match c {
            Const::Val(value, ty) => {
                self.visit_ty(ty);
                match value {
                    ConstValue::Scalar(Scalar::Ptr { provenance: CtfeProvenance { alloc, .. }, .. })
                    | ConstValue::Slice { alloc, .. }
                    | ConstValue::Indirect { alloc, .. } => self.visit_alloc_id(alloc),
                    ConstValue::Scalar(Scalar::Int { .. }) | ConstValue::ZeroSized => {}
                }
            }
            Const::Ty(ty, ct) => {
                self.visit_ty(ty);
                self.visit_type_const(ct);
            }
            Const::Unevaluated { def, args, ty, .. } => {
                self.visit_ty(ty);
                self.visit_def(def);
                self.visit_args(args);
            }
        }
    }
    fn visit_place(&mut self, projs: &ProjTable, place: &Place, context: PlaceContext, at: Location) {
        self.super_place(projs, place, context, at);
    }
    fn super_place(&mut self, projs: &ProjTable, place: &Place, mut context: PlaceContext, at: Location) {
        if place.proj.is_empty() {
            self.visit_local(&place.local, context, at);
            return;
        }
        if context.is_use() {
            context = if context.is_mutating_use() { Write(W::Projection) } else { Read(R::Projection) };
        }
        self.visit_local(&place.local, context, at);
        // Only Field/OpaqueCast/Subtype (a type) and Index (a local) have anything to visit.
        if projs.flags(place.proj) & (PROJ_HAS_TY | PROJ_HAS_INDEX) == 0 {
            return;
        }
        for elem in projs.elems(place.proj).iter().rev() {
            self.visit_projection_elem(elem, context, at);
        }
    }
    fn visit_projection_elem(&mut self, elem: &PlaceElem, context: PlaceContext, at: Location) {
        match elem {
            PlaceElem::Field(_, ty) | PlaceElem::OpaqueCast(ty) | PlaceElem::Subtype(ty) => self.visit_ty(ty),
            PlaceElem::Index(local) => self.visit_local(local, if context.is_use() { Read(R::Copy) } else { context }, at),
            PlaceElem::Deref | PlaceElem::ConstantIndex { .. } | PlaceElem::Subslice { .. } | PlaceElem::Downcast(..) => {}
        }
    }
    fn visit_user_type_projection(&mut self, user: &UserTypeProjection, at: Location) {
        let _ = at;
        self.visit_user_type_index(&user.base);
    }
    fn visit_assert(&mut self, arena: &MirArena, msg: &AssertKind, at: Location) {
        match msg {
            AssertKind::BoundsCheck { len: a, index: b }
            | AssertKind::Overflow(_, a, b)
            | AssertKind::MisalignedPointerDereference { required: a, found: b } => {
                self.visit_operand(arena, a, at);
                self.visit_operand(arena, b, at);
            }
            AssertKind::OverflowNeg(op) | AssertKind::DivisionByZero(op) | AssertKind::RemainderByZero(op) => self.visit_operand(arena, op, at),
            AssertKind::ResumedAfterReturn(_) | AssertKind::ResumedAfterPanic(_) | AssertKind::NullPointerDereference => {}
        }
    }
    fn visit_unwind(&mut self, unwind: &UnwindAction, at: Location) {
        if let UnwindAction::Cleanup(target) = unwind {
            self.visit_target(target, true, at);
        }
    }
    fn visit_source_info(&mut self, info: &SourceInfo) {
        self.visit_span(&info.span);
        self.visit_source_scope(&info.scope);
    }
    fn visit_local(&mut self, _local: &Local, _context: PlaceContext, _at: Location) {}
    fn visit_target(&mut self, _target: &BasicBlock, _unwind: bool, _at: Location) {}
    fn visit_ty(&mut self, _ty: &TyId) {}
    fn visit_def(&mut self, _def: &DefId) {}
    fn visit_region(&mut self, _region: &Region) {}
    fn visit_span(&mut self, _span: &Span) {}
    fn visit_source_scope(&mut self, _scope: &SourceScope) {}
    fn visit_user_type_index(&mut self, _index: &UserTypeAnnotationIndex) {}
    fn visit_user_type_annotation(&mut self, annotation: &CanonicalUserTypeAnnotation) {
        self.super_user_type_annotation(annotation);
    }
    fn super_user_type_annotation(&mut self, annotation: &CanonicalUserTypeAnnotation) {
        self.visit_span(&annotation.span);
        self.visit_ty(&annotation.inferred_ty);
    }
    fn visit_captured_place(&mut self, upvar: &CapturedPlace) {
        self.visit_ty(&upvar.root_ty);
        self.visit_ty(&upvar.ty);
        self.visit_span(&upvar.path_span);
        self.visit_span(&upvar.kind_span);
        for elem in &upvar.projection {
            if let PlaceElem::Field(_, ty) = elem {
                self.visit_ty(ty);
            }
        }
    }
    fn visit_alloc_id(&mut self, _alloc: &AllocId) {}
}

/// Constants, repeat lengths and user projections may be shared between nodes, so a changed one is
/// appended and named by the visited node alone; every other entry is rewritten in place.
pub trait MutVisitor {
    fn visit_body(&mut self, body: &mut Body) {
        self.super_body(body);
    }
    fn super_body(&mut self, body: &mut Body) {
        self.visit_def(&mut body.source.owner);
        match &mut body.source.kind {
            BodyKind::Promoted(parent, _) => self.visit_def(parent),
            BodyKind::Shim(ShimKind::DropGlue(ty) | ShimKind::Clone(ty)) => self.visit_ty(ty),
            _ => {}
        }
        let decls = &mut body.local_decls;
        for i in 0..decls.len() {
            self.visit_ty(&mut decls.tys[i]);
            let meta = &mut decls.meta[i];
            self.visit_source_info(&mut meta.source_info);
            self.visit_local_info(&mut body.arena.projs, &mut meta.local_info);
            // The hooks rewrite spans, places and defs inside the info, never its variant; resync anyway.
            decls.flags[i] = decls.flags[i].with_info(&decls.meta[i].local_info);
        }
        for (_, user) in decls.user_tys_mut() {
            self.visit_user_type_projection(user, Location::default());
        }
        for scope in &mut body.source_scopes {
            self.visit_span(&mut scope.span);
            if let Some(parent) = &mut scope.parent_scope {
                self.visit_source_scope(parent);
            }
        }
        for annotation in &mut body.user_type_annotations {
            self.visit_user_type_annotation(annotation);
        }
        for upvar in &mut body.upvars {
            self.visit_captured_place(upvar);
        }
        for debug in &mut body.var_debug_info {
            self.visit_source_info(&mut debug.source_info);
            self.visit_place(&mut body.arena.projs, &mut debug.place, Non(N::VarDebugInfo), Location::default());
        }
        if let Some(local) = &mut body.spread_arg {
            self.visit_local(local, Non(N::VarDebugInfo), Location::default());
        }
        if let Some(coro) = &mut body.coroutine {
            self.visit_ty(&mut coro.yield_ty);
            self.visit_ty(&mut coro.resume_ty);
        }
        for (i, block) in body.basic_blocks.iter_mut().enumerate() {
            self.visit_basic_block_data(&mut body.arena, BasicBlock(i as u32), block);
        }
        for promoted in &mut body.promoted {
            self.visit_body(promoted);
        }
    }
    fn visit_local_info(&mut self, projs: &mut ProjTable, info: &mut LocalInfo) {
        match info {
            LocalInfo::User(BindingForm::Var(var)) => {
                let VarBindingForm { opt_match_place, opt_ty_info, pat_span, introductions, .. } = &mut **var;
                if let Some((place, span)) = opt_match_place {
                    if let Some(place) = place {
                        self.visit_place(projs, place, Non(N::VarDebugInfo), Location::default());
                    }
                    self.visit_span(span);
                }
                if let Some(span) = opt_ty_info {
                    self.visit_span(span);
                }
                self.visit_span(pat_span);
                for introduction in introductions {
                    self.visit_span(&mut introduction.span);
                }
            }
            LocalInfo::User(BindingForm::RefForGuard(local)) => self.visit_local(local, Non(N::VarDebugInfo), Location::default()),
            LocalInfo::User(BindingForm::ImplicitSelf(_)) => {}
            LocalInfo::StaticRef { def_id, .. } | LocalInfo::ConstRef { def_id } => self.visit_def(def_id),
            LocalInfo::BlockTailTemp(info) => self.visit_span(&mut info.span),
            LocalInfo::AggregateTemp | LocalInfo::IfThenRescopeTemp { .. } | LocalInfo::DerefTemp | LocalInfo::FakeBorrow | LocalInfo::Boring => {}
        }
    }
    fn visit_basic_block_data(&mut self, arena: &mut MirArena, bb: BasicBlock, data: &mut BasicBlockData) {
        for (i, statement) in data.statements.iter_mut().enumerate() {
            self.visit_statement(arena, statement, Location { block: bb, statement_index: i });
        }
        if let Some(term) = &mut data.terminator {
            self.visit_terminator(arena, term, Location { block: bb, statement_index: data.statements.len() });
        }
    }
    fn visit_statement(&mut self, arena: &mut MirArena, statement: &mut Statement, at: Location) {
        self.super_statement(arena, statement, at);
    }
    fn super_statement(&mut self, arena: &mut MirArena, statement: &mut Statement, at: Location) {
        self.visit_source_info(&mut statement.source_info);
        match &mut statement.kind {
            StatementKind::Assign(place, rv) => {
                self.visit_place(&mut arena.projs, place, Write(W::Store), at);
                let mut rvalue = arena[*rv];
                self.visit_rvalue(arena, &mut rvalue, at);
                arena[*rv] = rvalue;
            }
            StatementKind::FakeRead(read) => {
                let mut place = arena[*read].place;
                self.visit_place(&mut arena.projs, &mut place, Read(R::Inspect), at);
                arena[*read].place = place;
            }
            StatementKind::SetDiscriminant { place, .. } => self.visit_place(&mut arena.projs, place, Write(W::SetDiscriminant), at),
            StatementKind::StorageLive(local) => self.visit_local(local, Non(N::StorageLive), at),
            StatementKind::StorageDead(local) => self.visit_local(local, Non(N::StorageDead), at),
            StatementKind::PlaceMention(place) => self.visit_place(&mut arena.projs, place, Read(R::PlaceMention), at),
            StatementKind::AscribeUserType(place, user, variance) => {
                self.visit_place(&mut arena.projs, place, Non(N::AscribeUserTy(*variance)), at);
                let mut projection = arena[*user].clone();
                self.visit_user_type_projection(&mut projection, at);
                if projection != arena[*user] {
                    *user = arena.alloc(projection);
                }
            }
            StatementKind::Intrinsic(NonDivergingIntrinsic::Assume(op)) => self.visit_operand(arena, op, at),
            StatementKind::Intrinsic(NonDivergingIntrinsic::CopyNonOverlapping(id)) => {
                let mut copy = arena[*id];
                self.visit_operand(arena, &mut copy.src, at);
                self.visit_operand(arena, &mut copy.dst, at);
                self.visit_operand(arena, &mut copy.count, at);
                arena[*id] = copy;
            }
            StatementKind::BackwardIncompatibleDropHint { place, .. } => self.visit_place(&mut arena.projs, place, Non(N::BackwardIncompatibleDropHint), at),
            StatementKind::ConstEvalCounter | StatementKind::Nop => {}
        }
    }
    fn visit_terminator(&mut self, arena: &mut MirArena, term: &mut Terminator, at: Location) {
        self.super_terminator(arena, term, at);
    }
    fn super_terminator(&mut self, arena: &mut MirArena, term: &mut Terminator, at: Location) {
        self.visit_source_info(&mut term.source_info);
        match &mut term.kind {
            TerminatorKind::Goto { target } => self.visit_target(target, false, at),
            TerminatorKind::SwitchInt { discr, targets } => {
                self.visit_operand(arena, discr, at);
                let blocks = arena[*targets].targets;
                for target in &mut arena[blocks] {
                    self.visit_target(target, false, at);
                }
                self.visit_target(&mut arena[*targets].otherwise, false, at);
            }
            TerminatorKind::Drop(id) => {
                let mut term = arena[*id];
                self.visit_place(&mut arena.projs, &mut term.place, Write(W::Drop), at);
                self.visit_target(&mut term.target, false, at);
                self.visit_unwind(&mut term.unwind, at);
                arena[*id] = term;
            }
            TerminatorKind::Call(id) => {
                let mut term = arena[*id];
                self.visit_operand(arena, &mut term.func, at);
                self.visit_operands(arena, term.args, at);
                self.visit_place(&mut arena.projs, &mut term.destination, Write(W::Call), at);
                if let Some(target) = &mut term.target {
                    self.visit_target(target, false, at);
                }
                self.visit_unwind(&mut term.unwind, at);
                self.visit_span(&mut term.fn_span);
                for span in &mut arena[term.arg_spans] {
                    self.visit_span(span);
                }
                arena[*id] = term;
            }
            TerminatorKind::TailCall(id) => {
                let mut term = arena[*id];
                self.visit_operand(arena, &mut term.func, at);
                self.visit_operands(arena, term.args, at);
                self.visit_span(&mut term.fn_span);
                for span in &mut arena[term.arg_spans] {
                    self.visit_span(span);
                }
                arena[*id] = term;
            }
            TerminatorKind::Assert(id) => {
                let mut term = arena[*id];
                self.visit_operand(arena, &mut term.cond, at);
                self.visit_assert(arena, &mut term.msg, at);
                self.visit_target(&mut term.target, false, at);
                self.visit_unwind(&mut term.unwind, at);
                arena[*id] = term;
            }
            TerminatorKind::Yield(id) => {
                let mut term = arena[*id];
                self.visit_operand(arena, &mut term.value, at);
                self.visit_place(&mut arena.projs, &mut term.resume_arg, Write(W::Yield), at);
                self.visit_target(&mut term.resume, false, at);
                if let Some(target) = &mut term.drop {
                    self.visit_target(target, false, at);
                }
                arena[*id] = term;
            }
            TerminatorKind::FalseEdge { real_target, imaginary_target } => {
                self.visit_target(real_target, false, at);
                self.visit_target(imaginary_target, false, at);
            }
            TerminatorKind::FalseUnwind { real_target, unwind } => {
                self.visit_target(real_target, false, at);
                self.visit_unwind(unwind, at);
            }
            TerminatorKind::Return => {
                // rustc visit.rs:531: return's implicit _0 operand cannot be renamed.
                let mut local = Local(0);
                self.visit_local(&mut local, Read(R::Move), at);
                assert_eq!(local, Local(0), "MutVisitor changed return's implicit local");
            }
            TerminatorKind::UnwindResume
            | TerminatorKind::UnwindTerminate(_)
            | TerminatorKind::Unreachable
            | TerminatorKind::CoroutineDrop
            | TerminatorKind::InlineAsm(_) => {}
        }
    }
    fn visit_rvalue(&mut self, arena: &mut MirArena, rv: &mut Rvalue, at: Location) {
        self.super_rvalue(arena, rv, at);
    }
    fn super_rvalue(&mut self, arena: &mut MirArena, rv: &mut Rvalue, at: Location) {
        match rv {
            Rvalue::Use(op) | Rvalue::UnaryOp(_, op) => self.visit_operand(arena, op, at),
            Rvalue::Repeat(op, len) => {
                self.visit_operand(arena, op, at);
                let mut count = arena[*len];
                self.visit_const(&mut count, at);
                if count != arena[*len] {
                    *len = arena.alloc(count);
                }
            }
            Rvalue::Ref(region, kind, place) => {
                self.visit_region(region);
                let context = match kind {
                    BorrowKind::Shared => Read(R::SharedBorrow),
                    BorrowKind::Fake(_) => Read(R::FakeBorrow),
                    BorrowKind::Mut { .. } => Write(W::Borrow),
                };
                self.visit_place(&mut arena.projs, place, context, at);
            }
            Rvalue::RawPtr(kind, place) => {
                let context = match kind {
                    RawPtrKind::Const => Read(R::RawBorrow),
                    RawPtrKind::Mut => Write(W::RawBorrow),
                    RawPtrKind::FakeForPtrMetadata => Read(R::Inspect),
                };
                self.visit_place(&mut arena.projs, place, context, at)
            }
            Rvalue::Discriminant(place) => self.visit_place(&mut arena.projs, place, Read(R::Inspect), at),
            Rvalue::CopyForDeref(place) => self.visit_place(&mut arena.projs, place, Read(R::Inspect), at),
            Rvalue::Cast(_, op, ty) => {
                self.visit_operand(arena, op, at);
                self.visit_ty(ty);
            }
            Rvalue::BinaryOp(_, ops) => {
                self.visit_operand(arena, &mut ops.0, at);
                self.visit_operand(arena, &mut ops.1, at);
            }
            Rvalue::ThreadLocalRef(def) => self.visit_def(def),
            Rvalue::Aggregate(kind, ops) => {
                self.visit_aggregate_kind(&mut arena[*kind]);
                self.visit_operands(arena, *ops, at);
            }
        }
    }
    /// Interned arguments: a visitor that rewrites them interns the new list itself.
    fn visit_args(&mut self, _args: &mut List<GenericArg>) {}
    fn visit_type_const(&mut self, _ct: &mut crate::consts::Const) {}
    fn visit_aggregate_kind(&mut self, kind: &mut AggregateKind) {
        match kind {
            AggregateKind::Array(ty) | AggregateKind::RawPtr(ty, _) => self.visit_ty(ty),
            AggregateKind::Adt(def, _, args, user, _) => {
                self.visit_def(def);
                self.visit_args(args);
                if let Some(user) = user {
                    self.visit_user_type_index(user);
                }
            }
            AggregateKind::Closure(_, args) | AggregateKind::Coroutine(_, args) | AggregateKind::CoroutineClosure(_, args) => self.visit_args(args),
            AggregateKind::Tuple => {}
        }
    }
    fn visit_operands(&mut self, arena: &mut MirArena, ops: Run<Operand>, at: Location) {
        for i in 0..ops.len() {
            let mut op = arena[ops][i];
            self.visit_operand(arena, &mut op, at);
            arena[ops][i] = op;
        }
    }
    fn visit_operand(&mut self, arena: &mut MirArena, op: &mut Operand, at: Location) {
        self.super_operand(arena, op, at);
    }
    fn super_operand(&mut self, arena: &mut MirArena, op: &mut Operand, at: Location) {
        match op {
            Operand::Copy(place) => self.visit_place(&mut arena.projs, place, Read(R::Copy), at),
            Operand::Move(place) => self.visit_place(&mut arena.projs, place, Read(R::Move), at),
            Operand::RuntimeChecks(_) => {}
            Operand::Constant(id) => {
                let mut c = arena[*id];
                self.visit_span(&mut c.span);
                if let Some(user) = &mut c.user_ty {
                    self.visit_user_type_index(user);
                }
                self.visit_const(&mut c.const_, at);
                if c != arena[*id] {
                    *id = arena.alloc(c);
                }
            }
        }
    }
    fn visit_const(&mut self, c: &mut Const, _at: Location) {
        match c {
            Const::Val(value, ty) => {
                self.visit_ty(ty);
                match value {
                    ConstValue::Scalar(Scalar::Ptr { provenance: CtfeProvenance { alloc, .. }, .. })
                    | ConstValue::Slice { alloc, .. }
                    | ConstValue::Indirect { alloc, .. } => self.visit_alloc_id(alloc),
                    ConstValue::Scalar(Scalar::Int { .. }) | ConstValue::ZeroSized => {}
                }
            }
            Const::Ty(ty, ct) => {
                self.visit_ty(ty);
                self.visit_type_const(ct);
            }
            Const::Unevaluated { def, args, ty, .. } => {
                self.visit_ty(ty);
                self.visit_def(def);
                self.visit_args(args);
            }
        }
    }
    fn visit_place(&mut self, projs: &mut ProjTable, place: &mut Place, context: PlaceContext, at: Location) {
        self.super_place(projs, place, context, at);
    }
    /// The table is append-only: a changed projection is re-interned into a new id, never
    /// rewritten in place, so other places sharing the old id (and ids held elsewhere, such as
    /// move paths) keep their meaning, and each occurrence gets its own rewritten elements.
    fn super_place(&mut self, projs: &mut ProjTable, place: &mut Place, context: PlaceContext, at: Location) {
        self.visit_local(&mut place.local, context, at);
        if place.proj.is_empty() || projs.flags(place.proj) & (PROJ_HAS_TY | PROJ_HAS_INDEX) == 0 {
            return;
        }
        let elems = projs.elems(place.proj);
        let mut inline = [PlaceElem::Deref; 8];
        let mut spilled = Vec::new();
        let buf: &mut [PlaceElem] = if elems.len() <= inline.len() {
            inline[..elems.len()].copy_from_slice(elems);
            &mut inline[..elems.len()]
        } else {
            spilled.extend_from_slice(elems);
            &mut spilled
        };
        let mut changed = false;
        for elem in buf.iter_mut() {
            let before = *elem;
            self.visit_projection_elem(elem, context, at);
            changed |= *elem != before;
        }
        if changed {
            place.proj = projs.intern_slice(buf);
        }
    }
    fn visit_projection_elem(&mut self, elem: &mut PlaceElem, context: PlaceContext, at: Location) {
        match elem {
            PlaceElem::Field(_, ty) | PlaceElem::OpaqueCast(ty) | PlaceElem::Subtype(ty) => self.visit_ty(ty),
            PlaceElem::Index(local) => self.visit_local(local, if context.is_use() { Read(R::Copy) } else { context }, at),
            PlaceElem::Deref | PlaceElem::ConstantIndex { .. } | PlaceElem::Subslice { .. } | PlaceElem::Downcast(..) => {}
        }
    }
    fn visit_user_type_projection(&mut self, user: &mut UserTypeProjection, at: Location) {
        let _ = at;
        self.visit_user_type_index(&mut user.base);
    }
    fn visit_assert(&mut self, arena: &mut MirArena, msg: &mut AssertKind, at: Location) {
        match msg {
            AssertKind::BoundsCheck { len: a, index: b }
            | AssertKind::Overflow(_, a, b)
            | AssertKind::MisalignedPointerDereference { required: a, found: b } => {
                self.visit_operand(arena, a, at);
                self.visit_operand(arena, b, at);
            }
            AssertKind::OverflowNeg(op) | AssertKind::DivisionByZero(op) | AssertKind::RemainderByZero(op) => self.visit_operand(arena, op, at),
            AssertKind::ResumedAfterReturn(_) | AssertKind::ResumedAfterPanic(_) | AssertKind::NullPointerDereference => {}
        }
    }
    fn visit_unwind(&mut self, unwind: &mut UnwindAction, at: Location) {
        if let UnwindAction::Cleanup(target) = unwind {
            self.visit_target(target, true, at);
        }
    }
    fn visit_source_info(&mut self, info: &mut SourceInfo) {
        self.visit_span(&mut info.span);
        self.visit_source_scope(&mut info.scope);
    }
    fn visit_local(&mut self, _local: &mut Local, _context: PlaceContext, _at: Location) {}
    fn visit_target(&mut self, _target: &mut BasicBlock, _unwind: bool, _at: Location) {}
    fn visit_ty(&mut self, _ty: &mut TyId) {}
    fn visit_def(&mut self, _def: &mut DefId) {}
    fn visit_region(&mut self, _region: &mut Region) {}
    fn visit_span(&mut self, _span: &mut Span) {}
    fn visit_source_scope(&mut self, _scope: &mut SourceScope) {}
    fn visit_user_type_index(&mut self, _index: &mut UserTypeAnnotationIndex) {}
    fn visit_user_type_annotation(&mut self, annotation: &mut CanonicalUserTypeAnnotation) {
        self.super_user_type_annotation(annotation);
    }
    fn super_user_type_annotation(&mut self, annotation: &mut CanonicalUserTypeAnnotation) {
        self.visit_span(&mut annotation.span);
        self.visit_ty(&mut annotation.inferred_ty);
    }
    fn visit_captured_place(&mut self, upvar: &mut CapturedPlace) {
        self.visit_ty(&mut upvar.root_ty);
        self.visit_ty(&mut upvar.ty);
        self.visit_span(&mut upvar.path_span);
        self.visit_span(&mut upvar.kind_span);
        for elem in &mut upvar.projection {
            if let PlaceElem::Field(_, ty) = elem {
                self.visit_ty(ty);
            }
        }
    }
    fn visit_alloc_id(&mut self, _alloc: &mut AllocId) {}
}
