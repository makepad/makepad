//! Extraction of validated promotion candidates into promoted bodies:
//! rustc_mir_transform/src/promote_consts.rs `Promoter` and `promote_candidates` (1.97.1).
use super::{Candidate, TempState};
use crate::fxhash::HashMap;
use crate::mir::visit::{MutVisitor, NonMutatingUseContext, PlaceContext};
use crate::mir::*;
use crate::tcx::Tcx;
use crate::types::{RegionId, TyId, TyKind};

struct Promoter<'a> {
    tcx: &'a Tcx,
    source: &'a mut Body,
    promoted: Body,
    temps: &'a mut Vec<TempState>,
    extra_statements: &'a mut Vec<(Location, Statement)>,

    /// If true, all nested temps are also kept in the source MIR, not moved to the promoted MIR.
    keep_original: bool,

    /// The allocations the promoted's constants name, copied from the source: the source's id to
    /// the promoted's own (allocation ids are local to a body).
    allocs: HashMap<AllocId, AllocId>,

    /// A cleared arena kept on the stack, for `promote_temp` to rewrite nodes in without allocating a Vec.
    scratch: &'a mut Option<MirArena>,
}

/// `LocalDecl::new`: a mutable temporary with no extra information.
fn local_decl(ty: TyId, span: Span, kind: LocalKind) -> LocalDecl {
    LocalDecl { ty, mutability: Mutability::Mut, user_ty: Vec::new(), source_info: SourceInfo { span, scope: SourceScope(0) }, kind, local_info: LocalInfo::Boring }
}

impl Promoter<'_> {
    fn new_block(&mut self) -> BasicBlock {
        let span = self.promoted.span;
        self.promoted.basic_blocks.push(BasicBlockData {
            statements: Vec::new(),
            terminator: Some(Terminator { source_info: SourceInfo { span, scope: SourceScope(0) }, kind: TerminatorKind::Return }),
            is_cleanup: false,
        });
        BasicBlock(self.promoted.basic_blocks.len() as u32 - 1)
    }

    fn assign(&mut self, dest: Local, rvalue: Rvalue, span: Span) {
        let last = self.promoted.basic_blocks.len() - 1;
        let kind = self.promoted.arena.assign(Place::local(dest), rvalue);
        self.promoted.basic_blocks[last].statements.push(Statement { source_info: SourceInfo { span, scope: SourceScope(0) }, kind });
    }

    fn is_temp_kind(&self, local: Local) -> bool {
        self.source.local_decls.kind(local) == LocalKind::Temp
    }

    fn unit_ty(&self) -> TyId {
        self.tcx.tys.intern(TyKind::Tuple(crate::types::List::EMPTY))
    }

    /// Copies the initialization of this temp to the promoted MIR, recursing through temps.
    fn promote_temp(&mut self, temp: Local) -> Local {
        let old_keep_original = self.keep_original;
        let loc = match self.temps[temp.0 as usize] {
            TempState::Defined { location, uses, .. } if uses > 0 => {
                if uses > 1 {
                    self.keep_original = true;
                }
                location
            }
            state => unreachable!("{temp:?} not promotable: {state:?}"),
        };
        if !self.keep_original {
            self.temps[temp.0 as usize] = TempState::PromotedOut;
        }

        let num_stmts = self.source.basic_blocks[loc.block.0 as usize].statements.len();
        let ty = self.source.local_decls.ty(temp);
        let decl_span = self.source.local_decls.source_info(temp).span;
        let new_temp = self.promoted.local_decls.push(local_decl(ty, decl_span, LocalKind::Temp));

        // First, take the Rvalue or Call out of the source MIR, or duplicate it, depending on
        // keep_original. Its nodes are rewritten in an arena of their own: a temp promoted on the way
        // appends to the promoted's, and takes another scratch arena.
        let mut scratch = self.scratch.take().unwrap_or_default();
        if loc.statement_index < num_stmts {
            let statement = self.source.basic_blocks[loc.block.0 as usize].statements[loc.statement_index];
            let span = statement.source_info.span;
            let StatementKind::Assign(_, rhs) = statement.kind else { unreachable!("{statement:?} is not an assignment") };
            let mut rvalue = scratch.import_rvalue(&self.source.arena, self.source.arena[rhs]);
            if !self.keep_original {
                let unit_ty = self.unit_ty();
                let unit = self.source.arena.constant(ConstOperand { span, user_ty: None, const_: Const::Val(ConstValue::ZeroSized, unit_ty) });
                self.source.arena[rhs] = Rvalue::Use(unit);
            }

            self.visit_rvalue(&mut scratch, &mut rvalue, loc);
            let rvalue = self.promoted.arena.import_rvalue(&scratch, rvalue);
            self.assign(new_temp, rvalue, span);
        } else {
            let terminator = self.source.basic_blocks[loc.block.0 as usize].terminator.as_mut().expect("unfinished block");
            let span = terminator.source_info.span;
            let TerminatorKind::Call(call) = terminator.kind else { unreachable!("{:?} not promotable", terminator.kind) };
            let source = &self.source.arena;
            let CallTerm { func, args, call_source, fn_span, arg_spans, target, .. } = source[call];
            if !self.keep_original {
                terminator.kind = TerminatorKind::Goto { target: target.expect("a promotable call returns") };
            }

            let mut func = scratch.import_operand(source, func);
            let args = scratch.import_operands(source, args);
            self.visit_operand(&mut scratch, &mut func, loc);
            self.visit_operands(&mut scratch, args, loc);

            let last = self.promoted.basic_blocks.len() - 1;
            let new_target = self.new_block();

            let promoted = &mut self.promoted.arena;
            let call = CallTerm {
                func: promoted.import_operand(&scratch, func),
                args: promoted.import_operands(&scratch, args),
                unwind: UnwindAction::Continue,
                destination: Place::local(new_temp),
                target: Some(new_target),
                call_source,
                fn_span,
                arg_spans: promoted.spans(self.source.arena[arg_spans].iter().copied()),
            };
            let kind = promoted.call(call);
            self.promoted.basic_blocks[last].terminator = Some(Terminator { source_info: SourceInfo { span, scope: SourceScope(0) }, kind });
        };
        if self.scratch.is_none() {
            scratch.clear();
            *self.scratch = Some(scratch);
        }

        self.keep_original = old_keep_original;
        new_temp
    }

    fn promote_candidate(mut self, candidate: Candidate, next_promoted_index: PromotedId) -> Body {
        let def = self.source.source.owner;
        let rvalue = {
            let tcx = self.tcx;
            let loc = candidate.location;
            let blocks = &mut self.source.basic_blocks;
            let local_decls = &mut self.source.local_decls;
            let arena = &mut self.source.arena;
            let statement = &mut blocks[loc.block.0 as usize].statements[loc.statement_index];
            let statement_source_info = statement.source_info;
            let StatementKind::Assign(_, borrow) = statement.kind else { unreachable!("candidate is not a borrow") };
            let Rvalue::Ref(region, borrow_kind, mut place) = arena[borrow] else { unreachable!("candidate is not a borrow") };

            // Use the underlying local for this (necessarily interior) borrow.
            debug_assert!(region == Region::ERASED);
            let ty = local_decls.ty(place.local);
            let span = statement_source_info.span;

            let mutable = matches!(borrow_kind, BorrowKind::Mut { .. });
            let ref_ty = tcx.tys.intern(TyKind::Ref(mutable, ty, RegionId::ERASED));

            place.proj = arena.projs.prepend(PlaceElem::Deref, place.proj);

            // Create a temp to hold the promoted reference. This is because `*r` requires `r` to be a
            // local, otherwise we would use the `promoted` directly.
            let mut promoted_ref = local_decl(ref_ty, span, LocalKind::Temp);
            promoted_ref.source_info = statement_source_info;
            let promoted_ref = local_decls.push(promoted_ref);
            self.temps.push(TempState::Unpromotable);
            debug_assert_eq!(self.temps.len(), local_decls.len());

            // The promoted body returns the reference; the constant naming it has the same type.
            self.promoted.span = span;
            self.promoted.local_decls.replace(Local(0), local_decl(ref_ty, span, LocalKind::Return));
            let promoted_operand = ConstOperand {
                span,
                user_ty: None,
                // the owner's identity arguments (erased): implied by `def`
                const_: Const::Unevaluated { def, args: crate::types::List::EMPTY, promoted: Some(next_promoted_index), ty: ref_ty },
            };

            let promoted_operand = arena.constant(promoted_operand);
            let promoted_ref_statement = Statement {
                source_info: statement_source_info,
                kind: arena.assign(Place::local(promoted_ref), Rvalue::Use(promoted_operand)),
            };
            self.extra_statements.push((loc, promoted_ref_statement));

            let borrowed = std::mem::replace(&mut place.local, promoted_ref);
            arena[borrow] = Rvalue::Ref(region, borrow_kind, place);
            Rvalue::Ref(Region::ERASED, borrow_kind, Place::local(borrowed))
        };

        let mut rvalue = rvalue;
        let start = self.new_block();
        assert_eq!(start, BasicBlock(0));
        // (a borrow has no nodes in an arena)
        self.visit_rvalue(&mut MirArena::default(), &mut rvalue, Location { block: BasicBlock(0), statement_index: usize::MAX });

        let span = self.promoted.span;
        self.assign(Local(0), rvalue, span);

        self.promoted
    }
}

/// Replaces all temporaries with their promoted counterparts. The rvalues and operands it visits
/// move from the source body into the promoted one, so every place is re-interned from the
/// source's projection table into the promoted's in `visit_place`; that of the arena the walk passes
/// along is unused.
impl MutVisitor for Promoter<'_> {
    fn visit_place(&mut self, _projs: &mut ProjTable, place: &mut Place, context: PlaceContext, at: Location) {
        if place.proj.is_empty() {
            self.visit_local(&mut place.local, context, at);
            return;
        }
        let mut elems = self.source.arena.projs.elems(place.proj).to_vec();
        self.visit_local(&mut place.local, context, at);
        // super_place: an Index names a local, visited as a copy when the place is used.
        let index_context = if context.is_use() { PlaceContext::NonMutatingUse(NonMutatingUseContext::Copy) } else { context };
        for elem in &mut elems {
            if let PlaceElem::Index(local) = elem {
                self.visit_local(local, index_context, at);
            }
        }
        place.proj = self.promoted.arena.projs.intern_slice(&elems);
    }

    fn visit_local(&mut self, local: &mut Local, _: PlaceContext, _: Location) {
        if self.is_temp_kind(*local) {
            *local = self.promote_temp(*local);
        }
    }

    /// A constant moved into the promoted keeps the allocations it names, copied into the promoted's
    /// own table.
    fn visit_alloc_id(&mut self, alloc: &mut AllocId) {
        if let Some(&mapped) = self.allocs.get(alloc) {
            *alloc = mapped;
            return;
        }
        let Some(global) = self.source.allocs.global(*alloc).cloned() else { return };
        let mapped = match global {
            GlobalAlloc::Memory(memory) => self.promoted.allocs.insert(memory),
            GlobalAlloc::Function { def, args } => self.promoted.allocs.insert_function(def, args),
            GlobalAlloc::Static(def) => self.promoted.allocs.static_alloc(def),
        };
        self.allocs.insert(*alloc, mapped);
        *alloc = mapped;
    }
}

pub(super) fn promote_candidates(tcx: &Tcx, body: &mut Body, mut temps: Vec<TempState>, candidates: Vec<Candidate>) -> Vec<Body> {
    // Visit candidates in reverse, in case they're nested.

    // eagerly fail fast
    if candidates.is_empty() {
        return Vec::new();
    }

    let mut promotions: Vec<Body> = Vec::new();

    let mut extra_statements = vec![];
    let mut scratch = None;
    for candidate in candidates.into_iter().rev() {
        let Location { block, statement_index } = candidate.location;
        if let StatementKind::Assign(place, _) = &body.basic_blocks[block.0 as usize].statements[statement_index].kind {
            if place.proj.is_empty() && temps[place.local.0 as usize] == TempState::PromotedOut {
                // Already promoted.
                continue;
            }
        }

        // Declare return place local so that the body is well formed.
        let never = tcx.tys.intern(TyKind::Never);
        let mut initial_locals = LocalDecls::new();
        initial_locals.push(local_decl(never, body.span, LocalKind::Return));

        let scope_index = body.basic_blocks[block.0 as usize].statements[statement_index].source_info.scope;
        let mut scope = body.source_scopes[scope_index.0 as usize].clone();
        scope.parent_scope = None;

        let index = PromotedId(promotions.len() as u32);
        let promoted = Body {
            phase: MirPhase::Analysis(AnalysisPhase::Initial),
            source: MirSource { owner: body.source.owner, kind: BodyKind::Promoted(body.source.owner, index) },
            basic_blocks: Vec::new(),
            local_decls: initial_locals,
            source_scopes: vec![scope],
            span: body.span,
            // the promoted shares the parent's user type annotations
            user_type_annotations: Vec::new(),
            upvars: Vec::new(),
            allocs: AllocMap::default(),
            var_debug_info: Vec::new(),
            arg_count: 0,
            spread_arg: None,
            promoted: Vec::new(),
            coroutine: None,
            arena: MirArena::default(),
        };

        let promoter = Promoter { promoted, tcx, source: body, temps: &mut temps, extra_statements: &mut extra_statements, keep_original: false, allocs: HashMap::default(), scratch: &mut scratch };

        promotions.push(promoter.promote_candidate(candidate, index));
    }

    // Insert each of `extra_statements` before its indicated location, which has to be done in
    // reverse location order, to not invalidate the rest.
    extra_statements.sort_by_key(|(loc, _)| std::cmp::Reverse((loc.block, loc.statement_index)));
    for (loc, statement) in extra_statements {
        body.basic_blocks[loc.block.0 as usize].statements.insert(loc.statement_index, statement);
    }

    // Eliminate assignments to, and drops of promoted temps.
    let promoted = |index: Local| temps[index.0 as usize] == TempState::PromotedOut;
    for block in &mut body.basic_blocks {
        block.statements.retain(|statement| match &statement.kind {
            StatementKind::Assign(place, _) => {
                if place.proj.is_empty() {
                    !promoted(place.local)
                } else {
                    true
                }
            }
            StatementKind::StorageLive(index) | StatementKind::StorageDead(index) => !promoted(*index),
            _ => true,
        });
        let terminator = block.terminator.as_mut().expect("unfinished block");
        if let TerminatorKind::Drop(id) = terminator.kind {
            let DropTerm { place, target, .. } = body.arena[id];
            if place.proj.is_empty() && promoted(place.local) {
                terminator.kind = TerminatorKind::Goto { target };
            }
        }
    }

    promotions
}
