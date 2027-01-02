use super::*;
use crate::contracts::BodyContractSummary;
use EffectBits as E;
use crate::borrowck::body::{BodyKind, CheckedBody};
use crate::fxhash::{HashMap, HashSet};
use crate::lang_items::LangItem;
use crate::mir::{self, Body, Operand, Place, PlaceTy, Rvalue, StatementKind, TerminatorKind as Term};
use crate::mir::build::{self, BuildCx, BuildRoot, driver::{BuildProvider, closure_children}};
use crate::mir::transform::{self, simplify};
use crate::program::{DefKind, NO_DEF};
use crate::tcx::{EvalCx, EvalState, RecursionLimit, Tcx, TypingEnv, TypingMode};
use crate::typeck::{adjustments::Adjust, Res};
use crate::types::{TyId, TyKind};
use crate::ast::{AsmDir, BlockId, ExprId, ExprKind, MacCall, Pat, Stmt, UnOp, ASM_MAY_UNWIND, ASM_NORETURN, NO_MAC_ARGS};

impl Node {
    fn site(&mut self, bits: E, rel: u32, name: impl Into<String>) {
        if bits.is_empty() { return; }
        self.sites.push(Site { bits, open: E::NONE, rel, name: name.into() });
    }

    fn unknown(&mut self, guaranteed: E, rel: u32, name: impl Into<String>) {
        self.sites.push(Site { bits: E::INDIRECT_OPEN, open: !guaranteed, rel, name: name.into() });
    }

    fn edge(&mut self, target: Target, rel: u32) {
        self.calls.push(Call { target, rel, held: None, args: Vec::new(), drop_args: Vec::new() });
    }

    fn indirect(&mut self, prog: &Program, d: DefId, rel: u32) -> Option<LockRank> {
        let c = contract(prog, d);
        self.unknown(c.forbid, rel, prog.def_path(d));
        // A declared acquisition still participates in lock ordering when
        // dynamic dispatch hides the identity of the implementation.
        if c.lock_rank.is_some() { self.edge(Target::Item(d), rel); }
        c.lock_rank
    }
}

/// Each function and its closures share one THIR root. Elaborate moves before
/// inspecting drops so that returning an owned value does not count as freeing it.
pub fn summarize(prog: &Program, tcx: &Tcx, body: &crate::typeck::Body) -> BodyEffectSummary {
    summarize_with_contracts(prog, tcx, body).0
}

pub fn summarize_with_contracts(prog: &Program, tcx: &Tcx, body: &crate::typeck::Body) -> (BodyEffectSummary, BodyContractSummary) {
    let mut summary = BodyContractSummary::default();
    let owner = CheckedBody { owner: body.def, kind: BodyKind::Function };
    let env = TypingEnv {
        limit: RecursionLimit::for_item(prog, body.def),
        param_env: body.param_env.unwrap_or_default(),
        mode: TypingMode::borrowck(tcx, prog, body.def),
    };
    let state = EvalState::new();
    let eval = EvalCx::new(prog, tcx, env, &state);
    let root = BuildRoot::new(BuildCx { prog, tcx, env, eval: &eval }, body);
    let provider = BuildProvider { prog, tcx, memo: Default::default() };
    let children = closure_children(prog, tcx, body);
    let cx = Extract { prog, tcx, env, file: body.file, children: &children, base: start(prog, body.def) };
    // std is built without overflow checks, but for the functions that check as their caller does
    let def = prog.def(body.def);
    let ast = &prog.files[def.file as usize].ast;
    let wraps = standard(prog, body.def) && ast.has_item(def.item)
        && !crate::lang_items::has_attr(prog, def.file, ast.list(ast.item(def.item).attrs), "rustc_inherit_overflow_checks");
    // Reserve all closure indices before appending any synthetic drop glue.
    let mut nodes = vec![Node::default(); children.len() + 1];
    for (index, item) in std::iter::once(owner).chain(children.iter().copied()).enumerate() {
        let mut node = Node::default();
        if index == 0 {
            let produces = contract(prog, body.def).produces;
            if !produces.is_empty() { node.site(produces, 0, prog.def_path(body.def)); }
        }
        let built = match &root {
            Ok(r) => build::build_mir(r, item).map_err(|e| (e.reason == build::UnsupportedReason::InlineAsm, format!("{:?}", e.reason))),
            Err(s) => Err((false, s.clone())),
        };
        match built {
            Ok(mut mir) => {
                if transform::mir_promoted(prog, tcx, env, &provider, &mut mir).is_err() {
                    if crate::contracts::needs_proof(prog, body) { summary.unavailable(index as u32); }
                    node.unknown(E::NONE, 0, "could not promote MIR");
                } else {
                    let safe = crate::contracts::prove(prog, tcx, body, &mir, index as u32, &mut summary);
                    cx.extract(&mut mir, &mut node, &mut nodes, &safe, index == 0 && wraps);
                }
            }
            Err((asm, reason)) => {
                if crate::contracts::needs_proof(prog, body) { summary.unavailable(index as u32); }
                match (asm && index == 0).then(|| audited_leaf(prog, tcx, env, body)).flatten() {
                    Some((rel, bits)) => node.site(bits, rel.saturating_sub(cx.base), "inline assembly (audited)"),
                    None => node.unknown(E::NONE, 0, format!("unverified MIR ({reason})")),
                }
            },
        }
        nodes[index] = node;
    }
    (BodyEffectSummary(nodes), summary)
}

/// An audited asm leaf: an item with `allow_effect(inline_asm, ..)` whose body is `asm!` blocks
/// fed by locals, constants, fields, casts, references and std's slice, pointer and integer
/// accessors, with nothing to drop. The MIR builder takes no asm, so the body is read in its
/// typed syntax; lowering refuses a block whose bytes break the audited policy (relax_backend
/// asm::policy). Returns its first block's position and the effects its blocks have.
fn audited_leaf(prog: &Program, tcx: &Tcx, env: TypingEnv, body: &crate::typeck::Body) -> Option<(u32, E)> {
    let c = contract(prog, body.def);
    if !c.allow.contains(E::INLINE_ASM) || body.locals.iter().any(|l| tcx.needs_drop(prog, env, l.ty)) {
        return None;
    }
    let mut leaf = Leaf { prog, tcx, body, ast: &prog.files[body.file as usize].ast, first: None };
    if !leaf.block(body.body?) {
        return None;
    }
    Some((leaf.first?, E::INLINE_ASM | super::bounded_loop::audited_asm_loops(&c)))
}

struct Leaf<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    body: &'a crate::typeck::Body,
    ast: &'a crate::ast::Ast,
    /// the first `asm!` block's position
    first: Option<u32>,
}

impl Leaf<'_> {
    fn block(&mut self, b: BlockId) -> bool {
        let ast = self.ast;
        ast.stmts(b).iter().all(|st| match *st {
            Stmt::Let(r) => {
                let l = ast.row(r);
                l.else_.get().is_none() && matches!(ast.pat(l.pat), Pat::Ident { sub, .. } if sub.get().is_none()) && l.init.get().is_none_or(|e| self.value(e))
            }
            Stmt::Expr(_, e) => self.stmt(e),
            Stmt::Item(_) | Stmt::Empty => true,
            Stmt::Attrs(_) => false,
        })
    }

    fn stmt(&mut self, e: ExprId) -> bool {
        match self.ast.expr(e).kind() {
            ExprKind::Block(b, _) | ExprKind::Unsafe(b) => self.block(b),
            ExprKind::Paren(x) => self.stmt(x),
            ExprKind::Mac(m) => self.asm(e, *self.ast.row(m)),
            _ => self.value(e),
        }
    }

    /// An `asm!` that neither unwinds, diverges, names a symbol nor jumps to Rust code.
    fn asm(&mut self, e: ExprId, m: MacCall) -> bool {
        let ast = self.ast;
        let file = &self.prog.files[self.body.file as usize];
        if m.args == NO_MAC_ARGS || ast.segs(m.path.segs).last().map(|s| file.seg_text(*s)) != Some("asm") {
            return false;
        }
        let Some(spec) = ast.mac_arg(m.args).asm.get() else { return false };
        if spec.options & (ASM_NORETURN | ASM_MAY_UNWIND) != 0 {
            return false;
        }
        let ops_ok = ast.list(spec.ops).iter().all(|op| match op.dir {
            AsmDir::Const => true,
            AsmDir::Sym | AsmDir::Label => false,
            _ => op.input.get().is_none_or(|x| self.value(x))
                && op.output.get().is_none_or(|y| matches!(ast.expr(y).kind(), ExprKind::Underscore) || self.value(y)),
        });
        self.first.get_or_insert(ast.expr(e).lo);
        ops_ok
    }

    /// An operand or place whose evaluation runs no code of its own: no call but std's
    /// accessors, no overloaded `Deref`, no arithmetic or index that may panic, no static.
    fn value(&self, e: ExprId) -> bool {
        let (prog, tcx, body) = (self.prog, self.tcx, self.body);
        if body.adjustments(e.0).is_some_and(|a| a.operand.iter().chain(a.value.iter()).any(|s| matches!(s.kind, Adjust::Deref(Some(_))))) {
            return false;
        }
        match self.ast.expr(e).kind() {
            ExprKind::Lit(_) => true,
            ExprKind::Path(_) => match body.res.get(&e.0) {
                Some(Res::Local(_) | Res::ConstParam(_)) => true,
                Some(Res::Def(d)) => matches!(prog.def(*d).kind, DefKind::Const | DefKind::AssocConst),
                _ => false,
            },
            ExprKind::Paren(x) | ExprKind::Field(x, _) | ExprKind::TupleField(x, _) | ExprKind::Cast(x, _) | ExprKind::AddrOf(_, _, x) => self.value(x),
            ExprKind::Unary(UnOp::Deref, x) => matches!(tcx.tys.kind(body.ty(x)), TyKind::Ref(..) | TyKind::Ptr(..)) && self.value(x),
            ExprKind::MethodCall(recv, row) => {
                let Some(m) = body.methods.get(&e.0) else { return false };
                let parent = prog.def(m.def).parent;
                let mut t = body.ty(recv);
                while let TyKind::Ref(_, inner, _) = *tcx.tys.kind(t) {
                    t = inner;
                }
                standard(prog, m.def) && parent != NO_DEF && prog.def(parent).kind == DefKind::Impl
                    && matches!(prog.name(m.def), "as_ptr" | "as_mut_ptr" | "len" | "is_empty" | "cast" | "cast_mut" | "cast_const" | "wrapping_add" | "wrapping_sub")
                    && matches!(tcx.tys.kind(t), TyKind::Slice(_) | TyKind::Array(..) | TyKind::Str | TyKind::Ptr(..) | TyKind::Int(_))
                    && self.value(recv) && self.ast.list(self.ast.row(row).args).iter().all(|&a| self.value(a))
            }
            _ => false,
        }
    }
}

struct Extract<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    env: TypingEnv,
    file: u32,
    children: &'a [CheckedBody],
    base: u32,
}

impl Extract<'_> {
    fn place_ty(&self, body: &Body, p: Place) -> Option<TyId> {
        let mut ty = PlaceTy::from_ty(body.local_decls.ty(p.local));
        for elem in body.arena.projs.elems(p.proj) { ty = ty.projection_ty(self.tcx, elem)?; }
        Some(ty.ty)
    }

    fn operand_ty(&self, body: &Body, op: &Operand) -> Option<TyId> {
        match op {
            Operand::Constant(c) => Some(body.arena[*c].const_.ty(&self.tcx.tys)),
            Operand::Copy(p) | Operand::Move(p) => self.place_ty(body, *p),
            Operand::RuntimeChecks(_) => None,
        }
    }

    fn callable(&self, mut ty: TyId) -> Option<Target> {
        loop {
            match *self.tcx.tys.kind(ty) {
                TyKind::Closure(file, e, _) if file == self.file => return self.children.iter().position(|b| b.kind == BodyKind::Closure(crate::ast::ExprId(e)))
                    .map(|i| Target::Closure(i as u32 + 1)),
                TyKind::FnDef(d, ..) => return Some(Target::Item(d)),
                TyKind::Param(i) => return Some(Target::Param(i)),
                TyKind::Ref(_, t, _) => ty = t,
                _ => return None,
            }
        }
    }

    fn extract(&self, body: &mut Body, node: &mut Node, nodes: &mut Vec<Node>, proven: &HashSet<usize>, wraps: bool) {
        let (unbounded, safe) = super::bounded_loop::unproven(self.prog, self.tcx, body);
        if let Some(span) = unbounded { node.site(E::UNBOUNDED_LOOP, span.lo.saturating_sub(self.base), "unproven loop"); }
        let mut ranked = HashMap::default();
        let mut ranges = Vec::new();
        for bb in simplify::preorder(body) {
            let i = bb.0 as usize;
            let block = &body.basic_blocks[i];
            if block.is_cleanup { continue; }
            for stmt in &block.statements {
                let StatementKind::Assign(dest, value) = &stmt.kind else { continue };
                let rel = stmt.source_info.span.lo.saturating_sub(self.base);
                if let mir::LocalInfo::StaticRef { def_id, .. } = body.local_decls.local_info_at(dest.local.0 as usize) {
                    let def = self.prog.def(*def_id);
                    let item = self.prog.files[def.file as usize].ast.item(def.item);
                    let mutable = matches!(item.kind, crate::ast::ItemKind::Static(true, ..));
                    let ty = body.local_decls.ty(dest.local);
                    if mutable || self.tcx.builtin_deref(ty).is_some_and(|t| !self.tcx.is_freeze(self.prog, self.env, t)) {
                        node.site(E::GLOBAL_MUT, rel, self.prog.def_path(*def_id));
                    }
                }
                if matches!(body.arena[*value], Rvalue::ThreadLocalRef(_)) { node.site(E::GLOBAL_MUT, rel, "thread-local state"); }
            }
            let Some(term) = &block.terminator else { continue };
            let rel = term.source_info.span.lo.saturating_sub(self.base);
            match &term.kind {
                Term::Assert(id) if wraps && matches!(body.arena[*id].msg, mir::AssertKind::OverflowNeg(_) | mir::AssertKind::Overflow(mir::BinOp::Add | mir::BinOp::Sub | mir::BinOp::Mul | mir::BinOp::Shl | mir::BinOp::Shr, ..)) => {}
                Term::Assert(id) if !safe.contains(&i) && !proven.contains(&i) => {
                    let kind = match body.arena[*id].msg {
                        mir::AssertKind::BoundsCheck { .. } => "bounds check",
                        mir::AssertKind::DivisionByZero(_) | mir::AssertKind::RemainderByZero(_) => "zero divisor",
                        mir::AssertKind::Overflow(..) => "arithmetic overflow",
                        _ => "unproven condition",
                    };
                    node.site(E::PANIC, rel, format!("MIR assertion ({kind})"));
                }
                // (built MIR holds no operands of a block to audit: see `audited_leaf`)
                Term::InlineAsm(_) => node.unknown(E::NONE, rel, "inline assembly"),
                // a std call whose only effect was the panic
                Term::Call(_) if proven.contains(&i) => {}
                Term::Call(_) | Term::TailCall(_) => {
                    let Some((func, args)) = term.callee(&body.arena) else { continue };
                    let first = node.calls.len();
                    if let Some(rank) = self.call(node, nodes, body, func, args, rel) { ranked.insert(i, rank); }
                    ranges.push((i, first..node.calls.len()));
                }
                _ => {}
            }
        }
        if !ranked.is_empty() {
            let held = super::lock_rank::held_ranks(self.tcx, body, &ranked);
            for (i, range) in ranges {
                for call in &mut node.calls[range] { call.held = held[i]; }
            }
        }
        if !body.basic_blocks.iter().any(|b| matches!(b.terminator.as_ref().map(|t| &t.kind), Some(Term::Drop(_)))) { return; }
        let provider = transform::QueryDrops { prog: self.prog, tcx: self.tcx, env: self.env };
        transform::cleanup_post_borrowck::cleanup_post_borrowck(body);
        body.phase = mir::MirPhase::Analysis(mir::AnalysisPhase::PostCleanup);
        if transform::elaborate_drops::elaborate_drops(body, &provider).is_err() {
            node.unknown(E::NONE, 0, "unverified drop glue");
            return;
        }
        for bb in simplify::preorder(body) {
            let block = &body.basic_blocks[bb.0 as usize];
            if block.is_cleanup { continue; }
            let Some(term) = &block.terminator else { continue };
            if let Term::Drop(id) = term.kind {
                let rel = term.source_info.span.lo.saturating_sub(self.base);
                if let Some(ty) = self.place_ty(body, body.arena[id].place) { self.drops(node, ty, rel); }
                else { node.unknown(E::NONE, rel, "unresolved drop place"); }
            }
        }
    }

    fn drops(&self, node: &mut Node, ty: TyId, rel: u32) {
        let (prog, tcx) = (self.prog, self.tcx);
        let mut work = vec![ty];
        let mut seen = HashSet::default();
        while let Some(t) = work.pop() {
            if !seen.insert(t) || !tcx.needs_drop(prog, self.env, t) { continue; }
            match *tcx.tys.kind(t) {
                TyKind::Param(i) => node.drop_params.push((i, rel)),
                TyKind::Tuple(ts) => work.extend_from_slice(tcx.tys.list(ts)),
                TyKind::Closure(_, _, a) => work.push(a.tupled_upvars_ty),
                TyKind::Array(t, _) | TyKind::Slice(t) => work.push(t),
                TyKind::Adt(d, args, _) => {
                    let Some(adt) = tcx.adts.get(&d) else {
                        node.unknown(E::NONE, rel, "unresolved destructor");
                        continue;
                    };
                    if adt.is_manually_drop() || adt.is_union { continue; }
                    if standard(prog, d) && owning(prog.name(d)) {
                        node.site(E::DEALLOC, rel, format!("Drop<{}>", prog.name(d)));
                        work.extend_from_slice(tcx.tys.list(args));
                        continue;
                    }
                    if let Some(drop) = tcx.adt_destructor(d) {
                        node.edge(Target::Item(drop.did), rel);
                    }
                    for variant in &adt.variants {
                        for field in &variant.fields { work.push(tcx.tys.subst(field.ty, tcx.tys.list(args))); }
                    }
                }
                TyKind::Dyn(..) => node.unknown(E::NONE, rel, "dynamic destructor"),
                TyKind::Alias(..) => match tcx.try_normalize_erasing_regions(prog, self.env, t) {
                    Ok(normalized) if normalized != t => work.push(normalized),
                    _ => node.unknown(E::NONE, rel, "unresolved destructor"),
                },
                _ => {}
            }
        }
    }

    /// The default Iterator reduction dispatches to Sum/Product on the
    /// result type. Only specialize when both that impl and every next()
    /// are known: a primitive result alone can still sum user-defined items.
    fn scalar_reduction(&self, d: DefId, args: &[TyId]) -> Option<(TyId, Option<Target>)> {
        let (prog, tcx) = (self.prog, self.tcx);
        if !matches!(prog.name(d), "sum" | "product") || tcx.lang_items.get(LangItem::Iterator) != Some(prog.def(d).parent) {
            return None;
        }
        let &[iter, result] = args else { return None };
        if !matches!(tcx.tys.kind(result), TyKind::Int(_) | TyKind::Float(_)) { return None; }
        let TyKind::Adt(adt, substs, _) = *tcx.tys.kind(iter) else { return None };
        let (source, callback) = if prog.def_path(adt) == "core::iter::adapters::Map" {
            let &[inner, f] = tcx.tys.list(substs) else { return None };
            let TyKind::Closure(_, _, closure) = *tcx.tys.kind(f) else { return None };
            let TyKind::FnPtr(_, output, ..) = *tcx.tys.kind(closure.sig_as_fn_ptr_ty()) else { return None };
            if output != result { return None; }
            (inner, Some(self.callable(f)?))
        } else {
            (iter, None)
        };
        let TyKind::Adt(source, params, _) = *tcx.tys.kind(source) else { return None };
        let &element = tcx.tys.list(params).first()?;
        if callback.is_none() && element != result { return None; }
        if prog.def_path(source) == "core::slice::iter::Iter"
            || (tcx.lang_items.get(LangItem::Range) == Some(source) && matches!(tcx.tys.kind(element), TyKind::Int(_))) {
            Some((iter, callback))
        } else {
            None
        }
    }

    /// These slice accessors forward directly to SliceIndex<[T]> for I.
    /// Resolve that call while I is still known, including custom impls.
    fn slice_index(&self, d: DefId, args: &[TyId]) -> Option<crate::instance::Instance> {
        let (prog, tcx) = (self.prog, self.tcx);
        if !matches!(prog.name(d), "get" | "get_mut" | "get_unchecked" | "get_unchecked_mut" | "index" | "index_mut")
            || receiver(prog, tcx, d) != Some("slice") { return None; }
        let &[element, index] = args else { return None };
        let trait_def = prog.lookup_in_scope(prog.def(d).scope, prog.syms.get("SliceIndex")?, true)?;
        if prog.def_path(trait_def) != "core::slice::index::SliceIndex" { return None; }
        let method = prog.lookup_in_container(trait_def, prog.def(d).name, false)?;
        let slice = tcx.tys.intern(TyKind::Slice(element));
        tcx.resolve_instance_raw(prog, self.env, method, &[index, slice]).ok()
    }

    /// std's blanket conversions, and `?` on a `Result`, only forward to `From` or `TryFrom` for
    /// their own types. Resolve that call while the types are known.
    fn conversion(&self, d: DefId, args: &[TyId]) -> Option<crate::instance::Instance> {
        let (prog, tcx) = (self.prog, self.tcx);
        if !matches!(prog.name(d), "into" | "try_into" | "from_residual") { return None; }
        let decl = prog.trait_item_def_id.get(&d).copied()?;
        let (container, method, types) = match (prog.def_path(prog.def(decl).parent).as_str(), args) {
            ("core::convert::Into", &[from, to]) => ("From", "from", [to, from]),
            ("core::convert::TryInto", &[from, to]) => ("TryFrom", "try_from", [to, from]),
            ("core::ops::FromResidual", &[_, from, to]) if receiver(prog, tcx, d) == Some("Result") => ("From", "from", [to, from]),
            _ => return None,
        };
        let core = prog.crates[prog.def(decl).krate as usize].root_mod;
        let module = prog.lookup_in_scope(core, prog.syms.get("convert")?, true)?;
        let container = prog.lookup_in_container(module, prog.syms.get(container)?, true)?;
        let method = prog.lookup_in_container(container, prog.syms.get(method)?, false)?;
        tcx.resolve_instance_raw(prog, self.env, method, &types).ok()
    }

    fn call(&self, node: &mut Node, nodes: &mut Vec<Node>, body: &Body, func: &Operand, operands: &[Operand], rel: u32) -> Option<u8> {
        let (prog, tcx) = (self.prog, self.tcx);
        let Some(TyKind::FnDef(mut d, params, _)) = self.operand_ty(body, func).map(|t| *tcx.tys.kind(t)) else {
            node.unknown(E::NONE, rel, "indirect function pointer");
            return None;
        };
        let resolved;
        let mut args = tcx.tys.list(params);
        let def = prog.def(d);
        if matches!(def.kind, DefKind::Struct | DefKind::Variant) { return None; }
        let trait_fn = def.parent != NO_DEF && prog.def(def.parent).kind == DefKind::Trait;
        if trait_fn {
            // The generic body cannot select a concrete PartialOrd impl.
            // Defer homogeneous comparisons to the caller's substitution.
            let comparison = match args {
                &[lhs, rhs] if lhs == rhs && tcx.lang_items.get(LangItem::PartialOrd) == Some(def.parent) => Some(lhs),
                &[lhs] if prog.name(d) == "cmp" && prog.def_path(def.parent) == "core::cmp::Ord" => Some(lhs),
                _ => None,
            };
            if let Some(TyKind::Param(p)) = comparison.map(|t| tcx.tys.kind(t)) {
                node.edge(Target::Compare(*p), rel);
                return None;
            }
            if standard(prog, d) && matches!(prog.name(def.parent), "Fn" | "FnMut" | "FnOnce") {
                if let Some(target) = args.first().and_then(|&t| self.callable(t)) {
                    node.edge(target, rel);
                } else {
                    node.unknown(E::NONE, rel, "indirect callable");
                }
                return None;
            }
            let dynamic = args.first().is_some_and(|&t| matches!(tcx.tys.kind(t), TyKind::Dyn(..)));
            if dynamic { return node.indirect(prog, d, rel); }
            if let Ok(instance) = tcx.resolve_instance_raw(prog, self.env, d, args) {
                if let crate::instance::InstanceKind::Item(item) = instance.def {
                    d = item;
                    resolved = instance.compact_args(tcx);
                    args = &resolved;
                }
            } else if !standard(prog, d) {
                return node.indirect(prog, d, rel);
            }
        }
        let indexed;
        if standard(prog, d) {
            if let Some(instance) = self.slice_index(d, args).or_else(|| self.conversion(d, args)) {
                if let crate::instance::InstanceKind::Item(item) = instance.def {
                    d = item;
                    indexed = instance.compact_args(tcx);
                    args = &indexed;
                }
            }
        }
        if standard(prog, d) {
            // Drop glue is implicit in this intrinsic even though its declaration
            // has no body. A slice drops the elements, never its backing store.
            if prog.name(d) == "drop_in_place" && prog.def(d).kind == DefKind::ForeignFn
                && prog.name(prog.def(d).parent) == "intrinsics_mem" {
                if let Some(&ty) = args.first() { self.drops(node, ty, rel); }
                else { node.unknown(E::NONE, rel, "unresolved drop glue"); }
                return None;
            }
            if let Some((iter, callback)) = self.scalar_reduction(d, args) {
                if let Some(target) = callback { node.edge(target, rel); }
                self.drops(node, iter, rel);
                if matches!(tcx.tys.kind(args[1]), TyKind::Int(_)) {
                    node.site(E::PANIC, rel, format!("integer {} overflow", prog.name(d)));
                }
                return None;
            }
            // The integer range's checked start < end makes both forward
            // and backward steps safe. Rev::next delegates to next_back.
            if matches!(prog.name(d), "next" | "next_back") {
                if let Some(&ty) = args.first() {
                    let builtin = match receiver(prog, tcx, d) {
                        Some("Range") => matches!(tcx.tys.kind(ty), TyKind::Int(_)),
                        // the remainder was split off, so each chunk is there whole
                        Some("ChunksExact") => prog.name(d) == "next",
                        Some("Rev") => matches!(*tcx.tys.kind(ty), TyKind::Adt(d, args, _)
                            if tcx.lang_items.get(LangItem::Range) == Some(d)
                            && tcx.tys.list(args).first().is_some_and(|&t| matches!(tcx.tys.kind(t), TyKind::Int(_)))),
                        _ => false,
                    };
                    if builtin { return None; }
                }
            }
            // Adapters can store their callback for invocation through another
            // generic trait method such as Iterator::next.
            if matches!(prog.name(d), "map" | "map_err" | "map_or" | "map_or_else" | "filter" | "filter_map"
                | "flat_map" | "fold" | "try_fold" | "reduce" | "inspect" | "for_each" | "try_for_each"
                | "find" | "find_map" | "position" | "any" | "all" | "and_then" | "or_else" | "unwrap_or_else"
                | "with" | "try_with" | "get_or_init" | "get_or_try_init" | "call_once" | "call_once_force"
                | "wait_while" | "wait_timeout_while" | "sort_by" | "sort_by_key" | "retain" | "resize_with") {
                for op in operands {
                    if let Some(target) = self.operand_ty(body, op).and_then(|t| self.callable(t)) {
                        node.edge(target, rel);
                    }
                }
            }
        }
        if prog.def(d).kind == DefKind::ForeignFn {
            let c = contract(prog, d);
            if !c.produces.is_empty() || c.lock_rank.is_some() {
                node.site(c.produces, rel, prog.def_path(d));
                if c.lock_rank.is_some() { node.edge(Target::Item(d), rel); }
                return c.lock_rank;
            }
        }
        if let Some((bits, name)) = primitive(prog, tcx, d) {
            node.site(bits, rel, name);
            return None;
        }
        if CheckedBody::item(prog, d).is_none() {
            let c = contract(prog, d);
            if c.produces.is_empty() { return node.indirect(prog, d, rel); }
            node.site(c.produces, rel, prog.def_path(d));
            return c.lock_rank;
        }
        let mut drop_args = Vec::new();
        for (i, &ty) in args.iter().enumerate() {
            if matches!(tcx.tys.kind(ty), TyKind::Const(_)) || !tcx.needs_drop(prog, self.env, ty) { continue; }
            let mut glue = Node { drop_glue: true, ..Default::default() };
            self.drops(&mut glue, ty, rel);
            if glue.sites.is_empty() && glue.calls.is_empty() && glue.drop_params.is_empty() { continue; }
            drop_args.push((i as u32, nodes.len() as u32));
            nodes.push(glue);
        }
        let args = args.iter().enumerate().filter_map(|(i, &ty)| {
            let target = match tcx.tys.kind(ty) {
                TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char => Target::Scalar,
                _ => self.callable(ty)?,
            };
            Some((i as u32, target))
        }).collect();
        node.calls.push(Call { target: Target::Item(d), rel, held: None, args, drop_args });
        contract(prog, d).lock_rank
    }
}

fn standard(prog: &Program, d: DefId) -> bool {
    matches!(prog.syms.str(prog.crates[prog.def(d).krate as usize].name), "core" | "std" | "alloc")
}

fn owning(name: &str) -> bool {
    matches!(name, "Vec" | "String" | "Box" | "Arc" | "Rc" | "Weak" | "VecDeque" | "HashSet" | "HashMap"
        | "BTreeMap" | "BTreeSet" | "BinaryHeap" | "LinkedList" | "CString" | "OsString" | "PathBuf")
}

pub(super) fn receiver<'a>(prog: &'a Program, tcx: &Tcx, d: DefId) -> Option<&'a str> {
    let parent = prog.def(d).parent;
    if parent == NO_DEF || prog.def(parent).kind != DefKind::Impl { return None; }
    match *tcx.tys.kind(tcx.impl_self(prog, parent)?) {
        TyKind::Adt(adt, ..) => Some(prog.name(adt)),
        TyKind::Slice(_) => Some("slice"),
        _ => None,
    }
}

/// Classify resolved functions, never method spelling alone. The Relax sysroot
/// defines many alloc types in core and reexports them through alloc and std.
fn primitive(prog: &Program, tcx: &Tcx, d: DefId) -> Option<(E, String)> {
    let def = prog.def(d);
    let name = prog.name(d);
    let file = &prog.files[def.file as usize];
    if file.ast.has_item(def.item) {
        for attr in file.ast.list(file.ast.item(def.item).attrs) {
            match file.tok_text(attr.toks.lo) {
                "rustc_allocator" | "rustc_allocator_zeroed" | "rustc_reallocator" => return Some((E::ALLOC, name.into())),
                "rustc_deallocator" => return Some((E::DEALLOC, name.into())),
                _ => {}
            }
        }
    }
    if def.kind == DefKind::ForeignFn {
        let bits = match name {
            "malloc" | "realloc" | "calloc" | "__rust_alloc" | "__rust_alloc_zeroed" | "__rust_realloc" => E::ALLOC,
            "free" | "__rust_dealloc" => E::DEALLOC,
            "relax_alloc" | "relax_alloc_zeroed" | "relax_realloc" | "relax_loader_realloc" if standard(prog, d) => E::ALLOC,
            "relax_dealloc" | "relax_loader_dealloc" if standard(prog, d) => E::DEALLOC,
            "pthread_mutex_lock" | "pthread_rwlock_rdlock" | "pthread_rwlock_wrlock" | "os_unfair_lock_lock"
            | "AcquireSRWLockExclusive" | "AcquireSRWLockShared" => E::LOCK,
            "pthread_cond_wait" | "pthread_cond_timedwait" | "futex" => E::LOCK | E::BLOCKING_WAIT,
            "sinf" | "cosf" | "sqrtf" | "sin" | "cos" | "sqrt" => E::NONE,
            _ if standard(prog, d) && def.parent != NO_DEF => match prog.name(def.parent) {
                "intrinsics_mem" | "intrinsics_int" | "intrinsics_atomic" | "intrinsics_simd"
                | "intrinsics_vx" | "intrinsics" => E::NONE,
                "intrinsics_rt" => match name {
                    "panic_impl" | "rethrow" | "abort" => E::PANIC,
                    "rust_alloc" | "rust_alloc_zeroed" | "rust_realloc" | "rust_loader_alloc" | "rust_loader_alloc_zeroed" => E::ALLOC,
                    "rust_dealloc" | "rust_loader_dealloc" => E::DEALLOC,
                    "tls_block" | "fp_env_set" => E::GLOBAL_MUT,
                    "args" | "fp_env_get" => E::CLOCK_ENV,
                    "caller_location" | "unreachable" | "panicking" | "cpuid" | "xgetbv" => E::NONE,
                    _ => return None,
                },
                _ => return None,
            },
            _ => return None,
        };
        return Some((bits, name.into()));
    }
    if !standard(prog, d) && !matches!(prog.syms.str(prog.crates[def.krate as usize].name), "relax_api" | "parking_lot") {
        return None;
    }
    let path = prog.def_path(d);
    let ty = receiver(prog, tcx, d).unwrap_or("");
    let allocator = def.parent != NO_DEF && matches!(prog.name(def.parent), "Allocator" | "GlobalAlloc");
    let mut bits = match (ty, name) {
        ("Mutex", "lock" | "try_lock") | ("RwLock", "read" | "write" | "try_read" | "try_write") => E::LOCK,
        ("Condvar", n) if n.starts_with("wait") => E::LOCK | E::BLOCKING_WAIT,
        ("Once", "call_once" | "call_once_force" | "wait" | "wait_force") | ("OnceLock", "initialize" | "get_or_init" | "get_or_try_init" | "wait") => E::LOCK | E::BLOCKING_WAIT,
        ("Receiver", "recv" | "recv_timeout" | "recv_deadline") | ("JoinHandle", "join") | ("SyncSender", "send")
        | ("Barrier", "wait") | ("Thread", "park") => E::LOCK | E::BLOCKING_WAIT,
        ("Instant" | "SystemTime", "now") => E::CLOCK_ENV,
        ("LocalKey", "with" | "try_with" | "set" | "replace") => E::GLOBAL_MUT,
        (_, "allocate" | "allocate_zeroed" | "grow" | "grow_zeroed" | "shrink" | "alloc" | "alloc_zeroed" | "realloc") if allocator => E::ALLOC,
        (_, "deallocate" | "dealloc") if allocator => E::DEALLOC,
        ("File" | "OpenOptions" | "DirEntry" | "ReadDir", _) => E::FS_IO,
        ("TcpStream" | "TcpListener" | "UdpSocket" | "UnixStream" | "UnixListener", _) => E::NET_IO,
        ("Stdin" | "Stdout" | "Stderr" | "Command" | "Child", _) => E::PROC_IO,
        _ => E::NONE,
    };
    if path.starts_with("std::fs::") { bits |= E::FS_IO; }
    if path.starts_with("std::net::") { bits |= E::NET_IO; }
    if path.starts_with("std::process::") || path.starts_with("std::io::stdio::") || matches!(name, "_print" | "_eprint") { bits |= E::PROC_IO; }
    if path.starts_with("std::env::") || path.starts_with("std::random::") { bits |= E::CLOCK_ENV; }
    if path.starts_with("std::thread::") && matches!(name, "sleep" | "sleep_ms" | "park" | "park_timeout") { bits |= E::BLOCKING_WAIT; }
    if (path.contains("::panicking::") && (name.starts_with("panic_") || matches!(name, "immediate_abort" | "assert_failed")))
        || name.starts_with("begin_panic") || matches!(name, "panic_fmt" | "panic_bounds_check" | "panic" | "handle_alloc_error") {
        bits |= E::PANIC;
    }
    if matches!(name, "alloc" | "alloc_zeroed" | "realloc" | "__rust_alloc" | "__rust_realloc") { bits |= E::ALLOC; }
    if matches!(name, "expect_failed" | "unwrap_failed" | "slice_error_fail" | "len_mismatch_fail") || (name.starts_with("slice_") && name.ends_with("_fail")) { bits |= E::PANIC; }
    if matches!(name, "dealloc" | "__rust_dealloc") { bits |= E::DEALLOC; }
    if bits.is_empty() { return None; }
    Some((bits, if ty.is_empty() { path } else { format!("{ty}::{name}") }))
}

#[cfg(test)]
mod tests {
    use super::super::{audit, verify};

    /// An audited leaf is one `inline_asm` site its own `allow_effect` admits: a realtime caller
    /// verifies and the audit lists the leaf. The same block unaudited stays unknown.
    #[test]
    fn audited_asm_leaves_verify_under_realtime_callers() {
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(r#"
            #[makepad::allow_effect(inline_asm, reads(src), writes(dst), nocapture(src, dst), reason = "copies one word")]
            pub unsafe fn copy_word(src: *const u64, dst: *mut u64) {
                let s = src.cast::<u64>();
                asm!("ldr {t}, [{s}]", "str {t}, [{d}]", s = in(reg) s, d = in(reg) dst, t = out(reg) _, options(nostack, preserves_flags));
            }
            pub unsafe fn raw_word(src: *const u64, dst: *mut u64) {
                asm!("ldr {t}, [{s}]", "str {t}, [{d}]", s = in(reg) src, d = in(reg) dst, t = out(reg) _, options(nostack, preserves_flags));
            }
            #[makepad::rt_audio]
            pub fn render(a: &u64, b: &mut u64) { unsafe { copy_word(a, b) } }
            #[makepad::rt_audio]
            pub fn render_raw(a: &u64, b: &mut u64) { unsafe { raw_word(a, b) } }
        "#, 2021, "asm_leaf");
        let mut crates = vec![false; prog.crates.len()];
        crates[user as usize] = true;
        let errors = verify(&prog, &tcx, &crates, Default::default());
        assert!(errors.iter().any(|e| e.contains("fn render_raw -> raw_word")), "{errors:#?}");
        assert!(!errors.iter().any(|e| e.contains("fn render ") || e.contains("copy_word")), "{errors:#?}");
        let listed = audit(&prog, &crates);
        assert!(listed.len() == 1 && listed[0].contains("asm_leaf::copy_word: allow_effect(inline_asm, reason = \"copies one word\")"), "{listed:?}");
    }
}
