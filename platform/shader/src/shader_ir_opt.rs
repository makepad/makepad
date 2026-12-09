//! Target-independent `ShaderIr` optimization pass shared by all GPU backends
//! (Mali Midgard, NVIDIA SASS, SPIR-V, Metal, GLSL, HLSL, WGSL, PTX).
//!
//! Runs after `shader_ir_inline::inline_entry` + `shader_ir_compute::prune_const_ifs`:
//! 1. **One-shot loop unwrapping:** `inline_entry` wraps every inlined helper call in
//!    `Stmt::Loop([..., Stmt::Break])`. Unwraps single-trip loops (and folds early-return
//!    `if (c) { ...; break; }` guards into structured `if / else`), eliminating synthetic
//!    loop back-edges, branches, and reconvergence barriers across every backend.
//! 2. **Single-assignment temp folding:** collapses `let mut tmp; tmp = val;` (emitted for
//!    every non-void inlined call result) into `let tmp = val;` inside the same block.
//! 3. **Constant folding, swizzle/construct/select simplification & algebraic identities:**
//!    IEEE-strict by default (`IrOptOptions::default()`), with optional `fast_math` for
//!    graphics draw shaders.
//! 4. **Immutable local copy/constant/read-only-global propagation & dead local/statement
//!    elimination**, followed by dead-expression (`live_exprs`) pruning.

use crate::shader_ir::*;

/// Configuration for [`optimize_entry`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IrOptOptions {
    /// Allow fast-math floating-point algebraic identities (`x + 0.0 -> x`, `x - 0.0 -> x`,
    /// `x * 1.0 -> x`, `x / 1.0 -> x`, `x * 0.0 -> 0.0`). Appropriate for graphics draw shaders;
    /// keep `false` for IEEE-strict compute kernels.
    pub fast_math: bool,
}

/// Optimize `entry` in `m` in place (target-independent).
///
/// Safe to invoke on any function, and especially effective immediately after
/// `shader_ir_inline::inline_entry` and `shader_ir_compute::prune_const_ifs`.
pub fn optimize_entry(m: &mut IrModule, entry: FuncId, opts: IrOptOptions) {
    let Some(f) = m.functions.get_mut(entry as usize) else {
        return;
    };
    // Borrow types/structs immutably by cloning only metadata needed during optimization.
    let meta = TypeMeta {
        types: m.types.clone(),
        structs: m.structs.clone(),
        globals: m.globals.clone(),
    };

    for _ in 0..4 {
        let mut changed = false;
        changed |= simplify_function_stmts(&meta, f);
        changed |= promote_single_assign_temps(f);
        changed |= propagate_immutable_locals(&meta, f);
        changed |= fold_and_simplify_exprs(&meta, f, opts);
        changed |= simplify_function_stmts(&meta, f);
        changed |= eliminate_dead_locals(&meta, f);
        if !changed {
            break;
        }
    }

    // Prune unreachable expressions to `Nop` (matches `prune_const_ifs`).
    let live = live_exprs(f);
    for (i, expr) in f.exprs.iter_mut().enumerate() {
        if !live[i] {
            expr.kind = ExprKind::Nop;
            expr.ty = TY_VOID;
        }
    }
}

struct TypeMeta {
    types: Vec<IrTy>,
    structs: Vec<IrStruct>,
    globals: Vec<IrGlobal>,
}

impl TypeMeta {
    fn get(&self, ty: TyId) -> &IrTy {
        &self.types[ty as usize]
    }

    fn lanes(&self, ty: TyId) -> u32 {
        match self.get(ty) {
            IrTy::Scalar(_) => 1,
            IrTy::Vec(n, _) => *n as u32,
            _ => 0,
        }
    }

    fn scalar_of(&self, ty: TyId) -> Option<IrScalar> {
        match self.get(ty) {
            IrTy::Scalar(s) | IrTy::Vec(_, s) => Some(*s),
            IrTy::Mat(..) => Some(IrScalar::F32),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Purity, lvalue/place tracking, and local/global mutation analysis
// ---------------------------------------------------------------------------

fn is_pure_expr(meta: &TypeMeta, f: &IrFunction, id: ExprId) -> bool {
    if id == NO_EXPR {
        return true;
    }
    let mut stack = vec![id];
    let mut visited = 0usize;
    while let Some(e) = stack.pop() {
        if e == NO_EXPR {
            continue;
        }
        visited += 1;
        if visited > 2048 {
            return false;
        }
        match &f.exprs[e as usize].kind {
            ExprKind::Lit(_)
            | ExprKind::Local(_)
            | ExprKind::Param(_)
            | ExprKind::Global(_)
            | ExprKind::PassMatrix(_)
            | ExprKind::InstanceIndex
            | ExprKind::InstanceTexWord(_)
            | ExprKind::EntryIn(_)
            | ExprKind::EntryOut(_)
            | ExprKind::Nop => {}
            ExprKind::Field(a, _)
            | ExprKind::Swizzle(a, _, _)
            | ExprKind::Deref(a)
            | ExprKind::Unary(_, a)
            | ExprKind::Convert(a)
            | ExprKind::Bitcast(a)
            | ExprKind::AddrOf(a)
            | ExprKind::TexSize(a) => stack.push(*a),
            ExprKind::Index(a, b) | ExprKind::Binary(_, a, b) | ExprKind::Range(a, b) => {
                stack.push(*a);
                stack.push(*b);
            }
            ExprKind::Select(a, b, c) => {
                stack.push(*a);
                stack.push(*b);
                stack.push(*c);
            }
            ExprKind::Construct(args) => stack.extend_from_slice(args),
            ExprKind::Builtin(b, args) => {
                if !b.speculatable() || matches!(b, Builtin::Dpdx | Builtin::Dpdy) {
                    return false;
                }
                stack.extend_from_slice(args);
            }
            ExprKind::Call(..)
            | ExprKind::Sample(_)
            | ExprKind::TexLoad(..)
            | ExprKind::DepthClip(..)
            | ExprKind::Error => return false,
        }
    }
    let _ = meta;
    true
}

fn mark_place_spine(f: &IrFunction, id: ExprId, place_exprs: &mut [bool]) {
    let mut cur = id;
    let mut guard = 0usize;
    while cur != NO_EXPR && guard < 128 {
        guard += 1;
        let idx = cur as usize;
        if place_exprs[idx] {
            break;
        }
        place_exprs[idx] = true;
        match f.exprs[idx].kind {
            ExprKind::Field(base, _)
            | ExprKind::Swizzle(base, _, _)
            | ExprKind::Index(base, _)
            | ExprKind::Deref(base)
            | ExprKind::AddrOf(base) => cur = base,
            _ => break,
        }
    }
}

fn collect_place_exprs(f: &IrFunction) -> Vec<bool> {
    let mut place_exprs = vec![false; f.exprs.len()];
    fn walk_stmts(f: &IrFunction, stmts: &[Stmt], place_exprs: &mut [bool]) {
        for s in stmts {
            match s {
                Stmt::Assign(lhs, _) | Stmt::CompoundAssign(lhs, _, _) => {
                    mark_place_spine(f, *lhs, place_exprs);
                }
                Stmt::If(_, a, b) => {
                    walk_stmts(f, a, place_exprs);
                    walk_stmts(f, b, place_exprs);
                }
                Stmt::For(_, _, _, body) | Stmt::Loop(body) => {
                    walk_stmts(f, body, place_exprs);
                }
                _ => {}
            }
        }
    }
    walk_stmts(f, &f.body, &mut place_exprs);
    let live = live_exprs(f);
    for (i, e) in f.exprs.iter().enumerate() {
        if !live[i] {
            continue;
        }
        match &e.kind {
            ExprKind::AddrOf(inner) => mark_place_spine(f, *inner, &mut place_exprs),
            ExprKind::Builtin(b, args) => {
                for (ai, &arg) in args.iter().enumerate() {
                    if b.place_arg(ai) {
                        mark_place_spine(f, arg, &mut place_exprs);
                    }
                }
            }
            _ => {}
        }
    }
    place_exprs
}

fn root_local_of_place(f: &IrFunction, mut id: ExprId) -> Option<LocalId> {
    for _ in 0..64 {
        if id == NO_EXPR {
            return None;
        }
        match f.exprs[id as usize].kind {
            ExprKind::Local(l) => return Some(l),
            ExprKind::Field(b, _)
            | ExprKind::Swizzle(b, _, _)
            | ExprKind::Index(b, _)
            | ExprKind::Deref(b)
            | ExprKind::AddrOf(b) => id = b,
            _ => return None,
        }
    }
    None
}

fn root_global_of_place(f: &IrFunction, mut id: ExprId) -> Option<GlobalId> {
    for _ in 0..64 {
        if id == NO_EXPR {
            return None;
        }
        match f.exprs[id as usize].kind {
            ExprKind::Global(g) => return Some(g),
            ExprKind::Field(b, _)
            | ExprKind::Swizzle(b, _, _)
            | ExprKind::Index(b, _)
            | ExprKind::Deref(b)
            | ExprKind::AddrOf(b) => id = b,
            _ => return None,
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Pass 1: Structured control-flow simplification & one-shot loop unwrapping
// ---------------------------------------------------------------------------

fn const_bool(f: &IrFunction, e: ExprId) -> Option<bool> {
    if e == NO_EXPR {
        return None;
    }
    match f.exprs[e as usize].kind {
        ExprKind::Lit(IrLit::Bool(v)) => Some(v),
        ExprKind::Unary(UnOp::Not, x) => const_bool(f, x).map(|v| !v),
        ExprKind::Binary(BinOp::LogicAnd, a, b) => match (const_bool(f, a), const_bool(f, b)) {
            (Some(false), _) => Some(false),
            (Some(true), r) => r,
            _ => None,
        },
        ExprKind::Binary(BinOp::LogicOr, a, b) => match (const_bool(f, a), const_bool(f, b)) {
            (Some(true), _) => Some(true),
            (Some(false), r) => r,
            _ => None,
        },
        _ => None,
    }
}

fn const_u32_or_i32(f: &IrFunction, e: ExprId) -> Option<i64> {
    if e == NO_EXPR {
        return None;
    }
    match f.exprs[e as usize].kind {
        ExprKind::Lit(IrLit::U32(v)) => Some(i64::from(v)),
        ExprKind::Lit(IrLit::I32(v)) => Some(i64::from(v)),
        ExprKind::Lit(IrLit::AbstractInt(v)) => Some(v),
        _ => None,
    }
}

fn is_terminator(s: &Stmt) -> bool {
    matches!(s, Stmt::Return(_) | Stmt::Break | Stmt::Continue | Stmt::Discard)
}

/// Returns `(has_outer_break, has_outer_continue)` targeting the enclosing loop (does NOT descend
/// into nested `For` / `Loop` statements).
fn loop_escapes(stmts: &[Stmt]) -> (bool, bool) {
    let mut brk = false;
    let mut cont = false;
    for s in stmts {
        match s {
            Stmt::Break => brk = true,
            Stmt::Continue => cont = true,
            Stmt::If(_, a, b) => {
                let (ba, ca) = loop_escapes(a);
                let (bb, cb) = loop_escapes(b);
                brk |= ba | bb;
                cont |= ca | cb;
            }
            Stmt::For(..) | Stmt::Loop(_) => {}
            _ => {}
        }
    }
    (brk, cont)
}

fn stmt_has_outer_break(s: &Stmt) -> bool {
    match s {
        Stmt::Break => true,
        Stmt::If(_, a, b) => loop_escapes(a).0 || loop_escapes(b).0,
        _ => false,
    }
}

/// Try to unwrap a `Stmt::Loop(body)` that has NO outer `Continue` and ends with `Stmt::Break`
/// (as emitted by `shader_ir_inline::inline_entry` for every inlined helper call).
///
/// Also folds structured early-return `if (c) { ...; break; }` guards into `if / else` chains!
fn try_unwrap_oneshot_loop(mut body: Vec<Stmt>) -> Result<Vec<Stmt>, Vec<Stmt>> {
    let (_, has_cont) = loop_escapes(&body);
    if has_cont {
        return Err(body);
    }
    let Some(last) = body.last() else {
        return Err(body);
    };
    match last {
        Stmt::Break => {
            // Strip trailing `Break` and check if all remaining outer `Break`s can fold into `If`/`Else`.
            body.pop();
            if !loop_escapes(&body).0 {
                return Ok(body);
            }
            // Walk backwards, absorbing trailing statements into the non-breaking arm of `If` guards.
            let mut tail: Vec<Stmt> = Vec::new();
            let mut ok = true;
            for stmt in body.into_iter().rev() {
                if !stmt_has_outer_break(&stmt) {
                    tail.push(stmt);
                    continue;
                }
                match stmt {
                    Stmt::If(c, mut then_b, mut else_b) => {
                        let then_ends_brk = matches!(then_b.last(), Some(Stmt::Break));
                        let else_ends_brk = matches!(else_b.last(), Some(Stmt::Break));
                        if then_ends_brk {
                            then_b.pop();
                        }
                        if else_ends_brk {
                            else_b.pop();
                        }
                        if loop_escapes(&then_b).0 || loop_escapes(&else_b).0 {
                            ok = false;
                            break;
                        }
                        // Reverse accumulated `tail` into forward execution order.
                        tail.reverse();
                        let new_if = match (then_ends_brk, else_ends_brk) {
                            (true, false) => {
                                else_b.extend(tail);
                                Stmt::If(c, then_b, else_b)
                            }
                            (false, true) => {
                                then_b.extend(tail);
                                Stmt::If(c, then_b, else_b)
                            }
                            (true, true) => {
                                // Both arms exit the one-shot loop: `tail` is unreachable!
                                Stmt::If(c, then_b, else_b)
                            }
                            (false, false) => {
                                ok = false;
                                break;
                            }
                        };
                        tail = vec![new_if];
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                tail.reverse();
                Ok(tail)
            } else {
                // Should not occur unless nested `if` had deeper breaks; cannot recover consumed
                // `body` cleanly unless we check beforehand — so check feasibility first below.
                unreachable!()
            }
        }
        Stmt::Return(_) | Stmt::Discard => {
            let prefix = &body[..body.len() - 1];
            if !loop_escapes(prefix).0 {
                Ok(body)
            } else {
                Err(body)
            }
        }
        _ => Err(body),
    }
}

fn can_unwrap_oneshot_loop(body: &[Stmt]) -> bool {
    if loop_escapes(body).1 {
        return false;
    }
    let Some(last) = body.last() else {
        return false;
    };
    match last {
        Stmt::Break => {
            let prefix = &body[..body.len() - 1];
            if !loop_escapes(prefix).0 {
                return true;
            }
            for stmt in prefix {
                if !stmt_has_outer_break(stmt) {
                    continue;
                }
                match stmt {
                    Stmt::If(_, then_b, else_b) => {
                        let tb = matches!(then_b.last(), Some(Stmt::Break));
                        let eb = matches!(else_b.last(), Some(Stmt::Break));
                        if !tb && !eb {
                            return false;
                        }
                        let tp = if tb { &then_b[..then_b.len() - 1] } else { then_b.as_slice() };
                        let ep = if eb { &else_b[..else_b.len() - 1] } else { else_b.as_slice() };
                        if loop_escapes(tp).0 || loop_escapes(ep).0 {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            true
        }
        Stmt::Return(_) | Stmt::Discard => !loop_escapes(&body[..body.len() - 1]).0,
        _ => false,
    }
}

fn simplify_stmts_rec(meta: &TypeMeta, f: &IrFunction, stmts: Vec<Stmt>, changed: &mut bool) -> Vec<Stmt> {
    let mut out = Vec::with_capacity(stmts.len());
    let mut it = stmts.into_iter();
    while let Some(stmt) = it.next() {
        match stmt {
            Stmt::Expr(e) if e == NO_EXPR || is_pure_expr(meta, f, e) => {
                *changed = true;
                continue;
            }
            Stmt::If(c, a, b) => {
                if let Some(taken) = const_bool(f, c) {
                    *changed = true;
                    let branch = simplify_stmts_rec(meta, f, if taken { a } else { b }, changed);
                    for s in branch {
                        let term = is_terminator(&s);
                        out.push(s);
                        if term {
                            if it.next().is_some() {
                                *changed = true;
                            }
                            return out;
                        }
                    }
                    continue;
                }
                let a = simplify_stmts_rec(meta, f, a, changed);
                let b = simplify_stmts_rec(meta, f, b, changed);
                if a.is_empty() && b.is_empty() && is_pure_expr(meta, f, c) {
                    *changed = true;
                    continue;
                }
                out.push(Stmt::If(c, a, b));
            }
            Stmt::For(v, s, e, body) => {
                if let (Some(sv), Some(ev)) = (const_u32_or_i32(f, s), const_u32_or_i32(f, e)) {
                    if sv >= ev {
                        *changed = true;
                        continue;
                    }
                }
                let body = simplify_stmts_rec(meta, f, body, changed);
                out.push(Stmt::For(v, s, e, body));
            }
            Stmt::Loop(body) => {
                let body = simplify_stmts_rec(meta, f, body, changed);
                if can_unwrap_oneshot_loop(&body) {
                    let unwrapped = try_unwrap_oneshot_loop(body).unwrap();
                    *changed = true;
                    for s in unwrapped {
                        let term = is_terminator(&s);
                        out.push(s);
                        if term {
                            if it.next().is_some() {
                                *changed = true;
                            }
                            return out;
                        }
                    }
                } else {
                    out.push(Stmt::Loop(body));
                }
            }
            other => {
                let term = is_terminator(&other);
                out.push(other);
                if term {
                    if it.next().is_some() {
                        *changed = true;
                    }
                    return out;
                }
            }
        }
    }
    out
}

fn simplify_function_stmts(meta: &TypeMeta, f: &mut IrFunction) -> bool {
    let mut changed = false;
    let body = std::mem::take(&mut f.body);
    f.body = simplify_stmts_rec(meta, f, body, &mut changed);
    changed
}

// ---------------------------------------------------------------------------
// Pass 2: Collapse `let mut tmp; ... tmp = val;` (single-write temps from inlining)
// ---------------------------------------------------------------------------

fn count_local_ops(f: &IrFunction) -> (Vec<u32>, Vec<u32>, Vec<bool>) {
    let n = f.locals.len();
    let mut init_count = vec![0u32; n];
    let mut write_count = vec![0u32; n];
    let mut addr_or_partial = vec![false; n];

    fn walk_stmts(
        f: &IrFunction,
        stmts: &[Stmt],
        init_count: &mut [u32],
        write_count: &mut [u32],
        addr_or_partial: &mut [bool],
    ) {
        for s in stmts {
            match s {
                Stmt::Local(l, _) => init_count[*l as usize] += 1,
                Stmt::Assign(lhs, _) => {
                    if let ExprKind::Local(l) = f.exprs[*lhs as usize].kind {
                        write_count[l as usize] += 1;
                    } else if let Some(l) = root_local_of_place(f, *lhs) {
                        write_count[l as usize] += 1;
                        addr_or_partial[l as usize] = true;
                    }
                }
                Stmt::CompoundAssign(lhs, _, _) => {
                    if let Some(l) = root_local_of_place(f, *lhs) {
                        write_count[l as usize] += 1;
                        addr_or_partial[l as usize] = true;
                    }
                }
                Stmt::For(l, _, _, body) => {
                    write_count[*l as usize] += 1;
                    addr_or_partial[*l as usize] = true;
                    walk_stmts(f, body, init_count, write_count, addr_or_partial);
                }
                Stmt::If(_, a, b) => {
                    walk_stmts(f, a, init_count, write_count, addr_or_partial);
                    walk_stmts(f, b, init_count, write_count, addr_or_partial);
                }
                Stmt::Loop(body) => {
                    walk_stmts(f, body, init_count, write_count, addr_or_partial);
                }
                _ => {}
            }
        }
    }

    walk_stmts(f, &f.body, &mut init_count, &mut write_count, &mut addr_or_partial);
    let live = live_exprs(f);
    for (i, e) in f.exprs.iter().enumerate() {
        if !live[i] {
            continue;
        }
        match &e.kind {
            ExprKind::AddrOf(inner) => {
                if let Some(l) = root_local_of_place(f, *inner) {
                    addr_or_partial[l as usize] = true;
                }
            }
            ExprKind::Builtin(b, args) => {
                for (ai, &arg) in args.iter().enumerate() {
                    if b.place_arg(ai) {
                        if let Some(l) = root_local_of_place(f, arg) {
                            addr_or_partial[l as usize] = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    (init_count, write_count, addr_or_partial)
}

fn expr_mentions_local(f: &IrFunction, id: ExprId, target: LocalId) -> bool {
    if id == NO_EXPR {
        return false;
    }
    let mut stack = vec![id];
    while let Some(e) = stack.pop() {
        if e == NO_EXPR {
            continue;
        }
        if let ExprKind::Local(l) = f.exprs[e as usize].kind {
            if l == target {
                return true;
            }
        }
        expr_children(&f.exprs[e as usize].kind, &mut stack);
    }
    false
}

fn stmt_mentions_local(f: &IrFunction, s: &Stmt, target: LocalId) -> bool {
    match s {
        Stmt::Local(l, e) => *l == target || expr_mentions_local(f, *e, target),
        Stmt::Assign(a, b) | Stmt::CompoundAssign(a, _, b) => {
            expr_mentions_local(f, *a, target) || expr_mentions_local(f, *b, target)
        }
        Stmt::Expr(e) | Stmt::Return(e) => expr_mentions_local(f, *e, target),
        Stmt::If(c, a, b) => {
            expr_mentions_local(f, *c, target)
                || a.iter().any(|st| stmt_mentions_local(f, st, target))
                || b.iter().any(|st| stmt_mentions_local(f, st, target))
        }
        Stmt::For(l, a, b, body) => {
            *l == target
                || expr_mentions_local(f, *a, target)
                || expr_mentions_local(f, *b, target)
                || body.iter().any(|st| stmt_mentions_local(f, st, target))
        }
        Stmt::Loop(body) => body.iter().any(|st| stmt_mentions_local(f, st, target)),
        Stmt::Break | Stmt::Continue | Stmt::Discard => false,
    }
}

fn promote_block(
    f: &IrFunction,
    stmts: &mut Vec<Stmt>,
    init_count: &[u32],
    write_count: &[u32],
    addr_or_partial: &[bool],
    changed: &mut bool,
) {
    // First recurse into nested blocks.
    for s in stmts.iter_mut() {
        match s {
            Stmt::If(_, a, b) => {
                promote_block(f, a, init_count, write_count, addr_or_partial, changed);
                promote_block(f, b, init_count, write_count, addr_or_partial, changed);
            }
            Stmt::For(_, _, _, body) | Stmt::Loop(body) => {
                promote_block(f, body, init_count, write_count, addr_or_partial, changed);
            }
            _ => {}
        }
    }

    // Look for `Stmt::Local(l, NO_EXPR)` followed in this exact block by its unique whole-local
    // `Stmt::Assign(Local(l), rhs)` with no intervening reference to `l`.
    let mut i = 0usize;
    while i < stmts.len() {
        let Stmt::Local(l, init) = stmts[i] else {
            i += 1;
            continue;
        };
        if init != NO_EXPR
            || init_count[l as usize] != 1
            || write_count[l as usize] != 1
            || addr_or_partial[l as usize]
        {
            i += 1;
            continue;
        }
        let mut found_assign = None;
        for j in (i + 1)..stmts.len() {
            if let Stmt::Assign(lhs, rhs) = stmts[j] {
                if matches!(f.exprs[lhs as usize].kind, ExprKind::Local(al) if al == l) {
                    if !expr_mentions_local(f, rhs, l) {
                        found_assign = Some((j, rhs));
                    }
                    break;
                }
            }
            if stmt_mentions_local(f, &stmts[j], l) {
                break;
            }
        }
        if let Some((j, rhs)) = found_assign {
            stmts[j] = Stmt::Local(l, rhs);
            stmts.remove(i);
            *changed = true;
            // Don't increment `i` since element `i` was removed.
        } else {
            i += 1;
        }
    }
}

fn promote_single_assign_temps(f: &mut IrFunction) -> bool {
    let (init_count, write_count, addr_or_partial) = count_local_ops(f);
    let mut changed = false;
    let mut body = std::mem::take(&mut f.body);
    promote_block(f, &mut body, &init_count, &write_count, &addr_or_partial, &mut changed);
    f.body = body;
    changed
}

// ---------------------------------------------------------------------------
// Pass 3: Immutable local copy / constant / read-only-global propagation
// ---------------------------------------------------------------------------

fn collect_written_globals(meta: &TypeMeta, f: &IrFunction) -> Vec<bool> {
    let mut written = vec![false; meta.globals.len()];
    for (i, g) in meta.globals.iter().enumerate() {
        if matches!(g.kind, IrGlobalKind::Io(IrIo::Storage(true) | IrIo::Workgroup)) {
            written[i] = true;
        }
    }
    fn walk_stmts(f: &IrFunction, stmts: &[Stmt], written: &mut [bool]) {
        for s in stmts {
            match s {
                Stmt::Assign(lhs, _) | Stmt::CompoundAssign(lhs, _, _) => {
                    if let Some(g) = root_global_of_place(f, *lhs) {
                        written[g as usize] = true;
                    }
                }
                Stmt::If(_, a, b) => {
                    walk_stmts(f, a, written);
                    walk_stmts(f, b, written);
                }
                Stmt::For(_, _, _, body) | Stmt::Loop(body) => walk_stmts(f, body, written),
                _ => {}
            }
        }
    }
    walk_stmts(f, &f.body, &mut written);
    let live = live_exprs(f);
    for (i, e) in f.exprs.iter().enumerate() {
        if !live[i] {
            continue;
        }
        match &e.kind {
            ExprKind::AddrOf(inner) => {
                if let Some(g) = root_global_of_place(f, *inner) {
                    written[g as usize] = true;
                }
            }
            ExprKind::Builtin(b, args) => {
                for (ai, &arg) in args.iter().enumerate() {
                    if b.place_arg(ai) {
                        if let Some(g) = root_global_of_place(f, arg) {
                            written[g as usize] = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    written
}

fn is_cheap_immutable_expr(
    f: &IrFunction,
    id: ExprId,
    immutable_local: &[bool],
    written_global: &[bool],
    depth: u32,
) -> bool {
    if id == NO_EXPR || depth > 8 {
        return false;
    }
    match &f.exprs[id as usize].kind {
        ExprKind::Lit(_) | ExprKind::PassMatrix(_) | ExprKind::InstanceIndex | ExprKind::Param(_) => true,
        ExprKind::Local(l) => immutable_local[*l as usize],
        ExprKind::Global(g) => !written_global[*g as usize],
        ExprKind::Field(base, _) | ExprKind::Swizzle(base, _, _) => {
            is_cheap_immutable_expr(f, *base, immutable_local, written_global, depth + 1)
        }
        ExprKind::Index(base, idx) => {
            matches!(f.exprs[*idx as usize].kind, ExprKind::Lit(_))
                && is_cheap_immutable_expr(f, *base, immutable_local, written_global, depth + 1)
        }
        _ => false,
    }
}

fn propagate_immutable_locals(meta: &TypeMeta, f: &mut IrFunction) -> bool {
    let (init_count, write_count, addr_or_partial) = count_local_ops(f);
    let n = f.locals.len();
    let mut init_expr = vec![NO_EXPR; n];

    fn find_inits(stmts: &[Stmt], init_expr: &mut [ExprId]) {
        for s in stmts {
            match s {
                Stmt::Local(l, e) => init_expr[*l as usize] = *e,
                Stmt::If(_, a, b) => {
                    find_inits(a, init_expr);
                    find_inits(b, init_expr);
                }
                Stmt::For(_, _, _, body) | Stmt::Loop(body) => find_inits(body, init_expr),
                _ => {}
            }
        }
    }
    find_inits(&f.body, &mut init_expr);

    let immutable_local: Vec<bool> = (0..n)
        .map(|l| init_count[l] == 1 && write_count[l] == 0 && !addr_or_partial[l] && init_expr[l] != NO_EXPR)
        .collect();
    let written_global = collect_written_globals(meta, f);

    // Determine which immutable locals can safely substitute their initializer directly.
    let mut subst: Vec<Option<ExprId>> = vec![None; n];
    for l in 0..n {
        if !immutable_local[l] {
            continue;
        }
        let init = init_expr[l];
        if f.ty_of(init) != f.locals[l].ty {
            continue;
        }
        if is_cheap_immutable_expr(f, init, &immutable_local, &written_global, 0) {
            // Avoid self-referential cycles (defensive).
            if !expr_mentions_local(f, init, l as LocalId) {
                subst[l] = Some(init);
            }
        }
    }

    if !subst.iter().any(Option::is_some) {
        return false;
    }

    let place_exprs = collect_place_exprs(f);
    let mut changed = false;
    for i in 0..f.exprs.len() {
        if place_exprs[i] {
            continue;
        }
        if let ExprKind::Local(l) = f.exprs[i].kind {
            if let Some(mut repl) = subst[l as usize] {
                // Follow transitive `Local -> Local` chains cleanly.
                for _ in 0..16 {
                    if let ExprKind::Local(l2) = f.exprs[repl as usize].kind {
                        if let Some(next) = subst[l2 as usize] {
                            if next == repl {
                                break;
                            }
                            repl = next;
                            continue;
                        }
                    }
                    break;
                }
                if f.exprs[repl as usize].ty == f.exprs[i].ty {
                    f.exprs[i].kind = f.exprs[repl as usize].kind.clone();
                    changed = true;
                }
            }
        }
    }
    changed
}

// ---------------------------------------------------------------------------
// Pass 4: Constant folding, swizzle/construct/select simplification & algebraic identities
// ---------------------------------------------------------------------------

fn lit_f32(f: &IrFunction, id: ExprId) -> Option<f32> {
    match f.exprs[id as usize].kind {
        ExprKind::Lit(IrLit::F32(v)) => Some(v),
        _ => None,
    }
}

fn is_f32_splat(meta: &TypeMeta, f: &IrFunction, id: ExprId, target: f32) -> bool {
    match &f.exprs[id as usize].kind {
        ExprKind::Lit(IrLit::F32(v)) => *v == target,
        ExprKind::Construct(args) if meta.scalar_of(f.exprs[id as usize].ty) == Some(IrScalar::F32) => {
            !args.is_empty() && args.iter().all(|&a| lit_f32(f, a) == Some(target))
        }
        _ => false,
    }
}

fn is_int_zero(f: &IrFunction, id: ExprId) -> bool {
    matches!(f.exprs[id as usize].kind, ExprKind::Lit(IrLit::I32(0) | IrLit::U32(0)))
}

fn is_int_one(f: &IrFunction, id: ExprId) -> bool {
    matches!(f.exprs[id as usize].kind, ExprKind::Lit(IrLit::I32(1) | IrLit::U32(1)))
}

fn fold_const_unary(op: UnOp, lit: IrLit) -> Option<IrLit> {
    match (op, lit) {
        (UnOp::Neg, IrLit::F32(v)) => Some(IrLit::F32(-v)),
        (UnOp::Neg, IrLit::I32(v)) => Some(IrLit::I32(v.wrapping_neg())),
        (UnOp::Not, IrLit::Bool(v)) => Some(IrLit::Bool(!v)),
        (UnOp::BitNot, IrLit::I32(v)) => Some(IrLit::I32(!v)),
        (UnOp::BitNot, IrLit::U32(v)) => Some(IrLit::U32(!v)),
        _ => None,
    }
}

fn fold_const_binary(op: BinOp, a: IrLit, b: IrLit) -> Option<IrLit> {
    match (a, b) {
        (IrLit::F32(x), IrLit::F32(y)) => match op {
            BinOp::Add => Some(IrLit::F32(x + y)),
            BinOp::Sub => Some(IrLit::F32(x - y)),
            BinOp::Mul => Some(IrLit::F32(x * y)),
            BinOp::Div if y != 0.0 => {
                let q = x / y;
                q.is_finite().then_some(IrLit::F32(q))
            }
            BinOp::Eq => Some(IrLit::Bool(x == y)),
            BinOp::Ne => Some(IrLit::Bool(x != y)),
            BinOp::Lt => Some(IrLit::Bool(x < y)),
            BinOp::Le => Some(IrLit::Bool(x <= y)),
            BinOp::Gt => Some(IrLit::Bool(x > y)),
            BinOp::Ge => Some(IrLit::Bool(x >= y)),
            _ => None,
        },
        (IrLit::I32(x), IrLit::I32(y)) => match op {
            BinOp::Add => Some(IrLit::I32(x.wrapping_add(y))),
            BinOp::Sub => Some(IrLit::I32(x.wrapping_sub(y))),
            BinOp::Mul => Some(IrLit::I32(x.wrapping_mul(y))),
            BinOp::Div if y != 0 && !(x == i32::MIN && y == -1) => Some(IrLit::I32(x / y)),
            BinOp::Rem if y != 0 && !(x == i32::MIN && y == -1) => Some(IrLit::I32(x % y)),
            BinOp::Shl if (0..32).contains(&y) => Some(IrLit::I32(x.wrapping_shl(y as u32))),
            BinOp::Shr if (0..32).contains(&y) => Some(IrLit::I32(x.wrapping_shr(y as u32))),
            BinOp::BitAnd => Some(IrLit::I32(x & y)),
            BinOp::BitOr => Some(IrLit::I32(x | y)),
            BinOp::BitXor => Some(IrLit::I32(x ^ y)),
            BinOp::Eq => Some(IrLit::Bool(x == y)),
            BinOp::Ne => Some(IrLit::Bool(x != y)),
            BinOp::Lt => Some(IrLit::Bool(x < y)),
            BinOp::Le => Some(IrLit::Bool(x <= y)),
            BinOp::Gt => Some(IrLit::Bool(x > y)),
            BinOp::Ge => Some(IrLit::Bool(x >= y)),
            _ => None,
        },
        (IrLit::U32(x), IrLit::U32(y)) => match op {
            BinOp::Add => Some(IrLit::U32(x.wrapping_add(y))),
            BinOp::Sub => Some(IrLit::U32(x.wrapping_sub(y))),
            BinOp::Mul => Some(IrLit::U32(x.wrapping_mul(y))),
            BinOp::Div if y != 0 => Some(IrLit::U32(x / y)),
            BinOp::Rem if y != 0 => Some(IrLit::U32(x % y)),
            BinOp::Shl if y < 32 => Some(IrLit::U32(x.wrapping_shl(y))),
            BinOp::Shr if y < 32 => Some(IrLit::U32(x.wrapping_shr(y))),
            BinOp::BitAnd => Some(IrLit::U32(x & y)),
            BinOp::BitOr => Some(IrLit::U32(x | y)),
            BinOp::BitXor => Some(IrLit::U32(x ^ y)),
            BinOp::Eq => Some(IrLit::Bool(x == y)),
            BinOp::Ne => Some(IrLit::Bool(x != y)),
            BinOp::Lt => Some(IrLit::Bool(x < y)),
            BinOp::Le => Some(IrLit::Bool(x <= y)),
            BinOp::Gt => Some(IrLit::Bool(x > y)),
            BinOp::Ge => Some(IrLit::Bool(x >= y)),
            _ => None,
        },
        (IrLit::Bool(x), IrLit::Bool(y)) => match op {
            BinOp::LogicAnd => Some(IrLit::Bool(x && y)),
            BinOp::LogicOr => Some(IrLit::Bool(x || y)),
            BinOp::Eq => Some(IrLit::Bool(x == y)),
            BinOp::Ne => Some(IrLit::Bool(x != y)),
            _ => None,
        },
        _ => None,
    }
}

fn fold_const_convert(lit: IrLit, dst_scalar: IrScalar) -> Option<IrLit> {
    match (lit, dst_scalar) {
        (IrLit::F32(v), IrScalar::F32) => Some(IrLit::F32(v)),
        (IrLit::I32(v), IrScalar::F32) => Some(IrLit::F32(v as f32)),
        (IrLit::U32(v), IrScalar::F32) => Some(IrLit::F32(v as f32)),
        (IrLit::Bool(v), IrScalar::F32) => Some(IrLit::F32(if v { 1.0 } else { 0.0 })),
        (IrLit::F32(v), IrScalar::I32) if v.is_finite() => Some(IrLit::I32(v as i32)),
        (IrLit::U32(v), IrScalar::I32) => Some(IrLit::I32(v as i32)),
        (IrLit::I32(v), IrScalar::I32) => Some(IrLit::I32(v)),
        (IrLit::F32(v), IrScalar::U32) if v.is_finite() && v >= 0.0 => Some(IrLit::U32(v as u32)),
        (IrLit::I32(v), IrScalar::U32) => Some(IrLit::U32(v as u32)),
        (IrLit::U32(v), IrScalar::U32) => Some(IrLit::U32(v)),
        (IrLit::F32(v), IrScalar::Bool) => Some(IrLit::Bool(v != 0.0)),
        (IrLit::I32(v), IrScalar::Bool) => Some(IrLit::Bool(v != 0)),
        (IrLit::U32(v), IrScalar::Bool) => Some(IrLit::Bool(v != 0)),
        (IrLit::Bool(v), IrScalar::Bool) => Some(IrLit::Bool(v)),
        _ => None,
    }
}

fn fold_and_simplify_exprs(meta: &TypeMeta, f: &mut IrFunction, opts: IrOptOptions) -> bool {
    let place_exprs = collect_place_exprs(f);
    let live = live_exprs(f);
    let mut changed = false;

    for i in 0..f.exprs.len() {
        if !live[i] || place_exprs[i] {
            continue;
        }
        let ty = f.exprs[i].ty;
        let replacement: Option<ExprKind> = match f.exprs[i].kind.clone() {
            ExprKind::Unary(op, x) => {
                if let ExprKind::Lit(lit) = f.exprs[x as usize].kind {
                    fold_const_unary(op, lit).map(ExprKind::Lit)
                } else if let ExprKind::Unary(inner_op, inner_x) = f.exprs[x as usize].kind {
                    if inner_op == op && f.exprs[inner_x as usize].ty == ty {
                        Some(f.exprs[inner_x as usize].kind.clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            ExprKind::Convert(src) => {
                if f.exprs[src as usize].ty == ty {
                    Some(f.exprs[src as usize].kind.clone())
                } else if let (ExprKind::Lit(lit), IrTy::Scalar(dst_s)) =
                    (f.exprs[src as usize].kind.clone(), meta.get(ty))
                {
                    fold_const_convert(lit, *dst_s).map(ExprKind::Lit)
                } else {
                    None
                }
            }
            ExprKind::Binary(op, a, b) => {
                if let (ExprKind::Lit(la), ExprKind::Lit(lb)) =
                    (f.exprs[a as usize].kind.clone(), f.exprs[b as usize].kind.clone())
                {
                    fold_const_binary(op, la, lb).map(ExprKind::Lit)
                } else {
                    let aty = f.exprs[a as usize].ty;
                    let bty = f.exprs[b as usize].ty;
                    match op {
                        BinOp::LogicAnd => match (const_bool(f, a), const_bool(f, b)) {
                            (Some(true), _) if bty == ty => Some(f.exprs[b as usize].kind.clone()),
                            (Some(false), _) if is_pure_expr(meta, f, b) => Some(ExprKind::Lit(IrLit::Bool(false))),
                            (_, Some(true)) if aty == ty => Some(f.exprs[a as usize].kind.clone()),
                            (_, Some(false)) if is_pure_expr(meta, f, a) => Some(ExprKind::Lit(IrLit::Bool(false))),
                            _ => None,
                        },
                        BinOp::LogicOr => match (const_bool(f, a), const_bool(f, b)) {
                            (Some(false), _) if bty == ty => Some(f.exprs[b as usize].kind.clone()),
                            (Some(true), _) if is_pure_expr(meta, f, b) => Some(ExprKind::Lit(IrLit::Bool(true))),
                            (_, Some(false)) if aty == ty => Some(f.exprs[a as usize].kind.clone()),
                            (_, Some(true)) if is_pure_expr(meta, f, a) => Some(ExprKind::Lit(IrLit::Bool(true))),
                            _ => None,
                        },
                        BinOp::Add if meta.scalar_of(ty).is_some_and(IrScalar::is_int) => {
                            if is_int_zero(f, b) && aty == ty {
                                Some(f.exprs[a as usize].kind.clone())
                            } else if is_int_zero(f, a) && bty == ty {
                                Some(f.exprs[b as usize].kind.clone())
                            } else {
                                None
                            }
                        }
                        BinOp::Sub if meta.scalar_of(ty).is_some_and(IrScalar::is_int) => {
                            if is_int_zero(f, b) && aty == ty {
                                Some(f.exprs[a as usize].kind.clone())
                            } else {
                                None
                            }
                        }
                        BinOp::Mul if meta.scalar_of(ty).is_some_and(IrScalar::is_int) => {
                            if is_int_one(f, b) && aty == ty {
                                Some(f.exprs[a as usize].kind.clone())
                            } else if is_int_one(f, a) && bty == ty {
                                Some(f.exprs[b as usize].kind.clone())
                            } else if is_int_zero(f, b) && bty == ty && is_pure_expr(meta, f, a) {
                                Some(f.exprs[b as usize].kind.clone())
                            } else if is_int_zero(f, a) && aty == ty && is_pure_expr(meta, f, b) {
                                Some(f.exprs[a as usize].kind.clone())
                            } else {
                                None
                            }
                        }
                        BinOp::BitOr | BinOp::BitXor if meta.scalar_of(ty).is_some_and(IrScalar::is_int) => {
                            if is_int_zero(f, b) && aty == ty {
                                Some(f.exprs[a as usize].kind.clone())
                            } else if is_int_zero(f, a) && bty == ty {
                                Some(f.exprs[b as usize].kind.clone())
                            } else {
                                None
                            }
                        }
                        BinOp::BitAnd if meta.scalar_of(ty).is_some_and(IrScalar::is_int) => {
                            if is_int_zero(f, b) && bty == ty && is_pure_expr(meta, f, a) {
                                Some(f.exprs[b as usize].kind.clone())
                            } else if is_int_zero(f, a) && aty == ty && is_pure_expr(meta, f, b) {
                                Some(f.exprs[a as usize].kind.clone())
                            } else {
                                None
                            }
                        }
                        BinOp::Shl | BinOp::Shr if is_int_zero(f, b) && aty == ty => {
                            Some(f.exprs[a as usize].kind.clone())
                        }
                        BinOp::Add if opts.fast_math && meta.scalar_of(ty) == Some(IrScalar::F32) => {
                            if is_f32_splat(meta, f, b, 0.0) && aty == ty {
                                Some(f.exprs[a as usize].kind.clone())
                            } else if is_f32_splat(meta, f, a, 0.0) && bty == ty {
                                Some(f.exprs[b as usize].kind.clone())
                            } else {
                                None
                            }
                        }
                        BinOp::Sub if opts.fast_math && meta.scalar_of(ty) == Some(IrScalar::F32) => {
                            if is_f32_splat(meta, f, b, 0.0) && aty == ty {
                                Some(f.exprs[a as usize].kind.clone())
                            } else {
                                None
                            }
                        }
                        BinOp::Mul if opts.fast_math && meta.scalar_of(ty) == Some(IrScalar::F32) => {
                            if is_f32_splat(meta, f, b, 1.0) && aty == ty {
                                Some(f.exprs[a as usize].kind.clone())
                            } else if is_f32_splat(meta, f, a, 1.0) && bty == ty {
                                Some(f.exprs[b as usize].kind.clone())
                            } else if is_f32_splat(meta, f, b, 0.0) && is_pure_expr(meta, f, a) {
                                if matches!(meta.get(ty), IrTy::Scalar(IrScalar::F32)) {
                                    Some(ExprKind::Lit(IrLit::F32(0.0)))
                                } else if bty == ty {
                                    Some(f.exprs[b as usize].kind.clone())
                                } else {
                                    None
                                }
                            } else if is_f32_splat(meta, f, a, 0.0) && is_pure_expr(meta, f, b) {
                                if matches!(meta.get(ty), IrTy::Scalar(IrScalar::F32)) {
                                    Some(ExprKind::Lit(IrLit::F32(0.0)))
                                } else if aty == ty {
                                    Some(f.exprs[a as usize].kind.clone())
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                        BinOp::Div if opts.fast_math && meta.scalar_of(ty) == Some(IrScalar::F32) => {
                            if is_f32_splat(meta, f, b, 1.0) && aty == ty {
                                Some(f.exprs[a as usize].kind.clone())
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                }
            }
            ExprKind::Select(c, a, b) => {
                if let Some(cv) = const_bool(f, c) {
                    if cv && is_pure_expr(meta, f, b) && f.exprs[a as usize].ty == ty {
                        Some(f.exprs[a as usize].kind.clone())
                    } else if !cv && is_pure_expr(meta, f, a) && f.exprs[b as usize].ty == ty {
                        Some(f.exprs[b as usize].kind.clone())
                    } else {
                        None
                    }
                } else if a == b && is_pure_expr(meta, f, c) && f.exprs[a as usize].ty == ty {
                    Some(f.exprs[a as usize].kind.clone())
                } else {
                    None
                }
            }
            ExprKind::Swizzle(base, lanes, count) => {
                let base_ty = f.exprs[base as usize].ty;
                let base_lanes = meta.lanes(base_ty);
                let is_identity = base_lanes == u32::from(count)
                    && (0..count as usize).all(|k| lanes[k] == k as u8);
                if is_identity && base_ty == ty {
                    Some(f.exprs[base as usize].kind.clone())
                } else if let ExprKind::Swizzle(inner, inner_lanes, _) = f.exprs[base as usize].kind {
                    let mut composed = [0u8; 4];
                    for k in 0..count as usize {
                        composed[k] = inner_lanes[lanes[k] as usize];
                    }
                    Some(ExprKind::Swizzle(inner, composed, count))
                } else if let ExprKind::Construct(args) = &f.exprs[base as usize].kind {
                    if count == 1 && args.len() == 1 && f.exprs[args[0] as usize].ty == ty {
                        Some(f.exprs[args[0] as usize].kind.clone())
                    } else if count == 1
                        && args.len() == base_lanes as usize
                        && args.iter().all(|&a| meta.lanes(f.exprs[a as usize].ty) == 1 && is_pure_expr(meta, f, a))
                    {
                        let chosen = args[lanes[0] as usize];
                        if f.exprs[chosen as usize].ty == ty {
                            Some(f.exprs[chosen as usize].kind.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            ExprKind::Field(base, fi) => {
                if let (ExprKind::Construct(args), IrTy::Struct(sid)) =
                    (&f.exprs[base as usize].kind, meta.get(f.exprs[base as usize].ty))
                {
                    let idx = fi as usize;
                    if args.len() == meta.structs[*sid as usize].fields.len()
                        && idx < args.len()
                        && args.iter().all(|&a| is_pure_expr(meta, f, a))
                        && f.exprs[args[idx] as usize].ty == ty
                    {
                        Some(f.exprs[args[idx] as usize].kind.clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(new_kind) = replacement {
            f.exprs[i].kind = new_kind;
            changed = true;
        }
    }
    changed
}

// ---------------------------------------------------------------------------
// Pass 5: Dead local & dead pure-assignment elimination
// ---------------------------------------------------------------------------

fn count_local_reads(f: &IrFunction) -> (Vec<u32>, Vec<bool>) {
    let n = f.locals.len();
    let mut reads = vec![0u32; n];
    let mut addr_taken = vec![false; n];

    fn walk_expr(f: &IrFunction, id: ExprId, reads: &mut [u32], addr_taken: &mut [bool]) {
        if id == NO_EXPR {
            return;
        }
        let mut stack = vec![id];
        while let Some(e) = stack.pop() {
            if e == NO_EXPR {
                continue;
            }
            match &f.exprs[e as usize].kind {
                ExprKind::Local(l) => reads[*l as usize] += 1,
                ExprKind::AddrOf(inner) => {
                    if let Some(l) = root_local_of_place(f, *inner) {
                        addr_taken[l as usize] = true;
                        reads[l as usize] += 1;
                    }
                    stack.push(*inner);
                }
                ExprKind::Builtin(b, args) => {
                    for (ai, &arg) in args.iter().enumerate() {
                        if b.place_arg(ai) {
                            if let Some(l) = root_local_of_place(f, arg) {
                                addr_taken[l as usize] = true;
                                reads[l as usize] += 1;
                            }
                        }
                        stack.push(arg);
                    }
                }
                other => expr_children(other, &mut stack),
            }
        }
    }

    fn walk_stmts(f: &IrFunction, stmts: &[Stmt], reads: &mut [u32], addr_taken: &mut [bool]) {
        for s in stmts {
            match s {
                Stmt::Local(_, e) | Stmt::Expr(e) | Stmt::Return(e) => {
                    walk_expr(f, *e, reads, addr_taken);
                }
                Stmt::Assign(lhs, rhs) => {
                    walk_expr(f, *rhs, reads, addr_taken);
                    // Whole-local assignment does NOT read `lhs`; partial/indexed writes may read
                    // index sub-expressions or keep the struct alive.
                    if !matches!(f.exprs[*lhs as usize].kind, ExprKind::Local(_)) {
                        walk_expr(f, *lhs, reads, addr_taken);
                    }
                }
                Stmt::CompoundAssign(lhs, _, rhs) => {
                    walk_expr(f, *lhs, reads, addr_taken);
                    walk_expr(f, *rhs, reads, addr_taken);
                }
                Stmt::If(c, a, b) => {
                    walk_expr(f, *c, reads, addr_taken);
                    walk_stmts(f, a, reads, addr_taken);
                    walk_stmts(f, b, reads, addr_taken);
                }
                Stmt::For(l, a, b, body) => {
                    reads[*l as usize] += 1;
                    walk_expr(f, *a, reads, addr_taken);
                    walk_expr(f, *b, reads, addr_taken);
                    walk_stmts(f, body, reads, addr_taken);
                }
                Stmt::Loop(body) => walk_stmts(f, body, reads, addr_taken),
                Stmt::Break | Stmt::Continue | Stmt::Discard => {}
            }
        }
    }

    walk_stmts(f, &f.body, &mut reads, &mut addr_taken);
    (reads, addr_taken)
}

fn strip_dead_locals_stmts(
    meta: &TypeMeta,
    f: &IrFunction,
    stmts: Vec<Stmt>,
    reads: &[u32],
    addr_taken: &[bool],
    changed: &mut bool,
) -> Vec<Stmt> {
    let mut out = Vec::with_capacity(stmts.len());
    for s in stmts {
        match s {
            Stmt::Local(l, init) if reads[l as usize] == 0 && !addr_taken[l as usize] => {
                *changed = true;
                if init != NO_EXPR && !is_pure_expr(meta, f, init) {
                    out.push(Stmt::Expr(init));
                }
            }
            Stmt::Assign(lhs, rhs)
                if matches!(f.exprs[lhs as usize].kind, ExprKind::Local(l) if reads[l as usize] == 0 && !addr_taken[l as usize]) =>
            {
                *changed = true;
                if !is_pure_expr(meta, f, rhs) {
                    out.push(Stmt::Expr(rhs));
                }
            }
            Stmt::If(c, a, b) => {
                let a = strip_dead_locals_stmts(meta, f, a, reads, addr_taken, changed);
                let b = strip_dead_locals_stmts(meta, f, b, reads, addr_taken, changed);
                out.push(Stmt::If(c, a, b));
            }
            Stmt::For(l, a, b, body) => {
                let body = strip_dead_locals_stmts(meta, f, body, reads, addr_taken, changed);
                out.push(Stmt::For(l, a, b, body));
            }
            Stmt::Loop(body) => {
                let body = strip_dead_locals_stmts(meta, f, body, reads, addr_taken, changed);
                out.push(Stmt::Loop(body));
            }
            other => out.push(other),
        }
    }
    out
}

fn eliminate_dead_locals(meta: &TypeMeta, f: &mut IrFunction) -> bool {
    let (reads, addr_taken) = count_local_reads(f);
    let mut changed = false;
    let body = std::mem::take(&mut f.body);
    f.body = strip_dead_locals_stmts(meta, f, body, &reads, &addr_taken, &mut changed);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_live_id::LiveId;

    #[test]
    fn unwraps_inlined_oneshot_loops_and_early_return_guards() {
        let mut m = IrModule::default();
        let mut f = IrFunction::new("entry".into(), TY_VOID);
        let g = m.global(IrGlobalKind::VertexPosition, LiveId(1), TY_F32);
        let res = f.local(LiveId(0), 0, TY_F32, true, LocalKind::Temp);
        let res_e = f.expr(ExprKind::Local(res), TY_F32);
        let cond = f.expr(ExprKind::Global(m.global(IrGlobalKind::Io(IrIo::Uniform), LiveId(2), TY_BOOL)), TY_BOOL);
        let c1 = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
        let c2 = f.expr(ExprKind::Lit(IrLit::F32(2.0)), TY_F32);
        let g_e = f.expr(ExprKind::Global(g), TY_F32);
        f.body = vec![
            Stmt::Local(res, NO_EXPR),
            Stmt::Loop(vec![
                Stmt::If(cond, vec![Stmt::Assign(res_e, c1), Stmt::Break], vec![]),
                Stmt::Assign(res_e, c2),
                Stmt::Break,
            ]),
            Stmt::Assign(g_e, res_e),
        ];
        m.functions.push(f);
        optimize_entry(&mut m, 0, IrOptOptions { fast_math: true });
        let body = &m.functions[0].body;
        assert!(
            !body.iter().any(|s| matches!(s, Stmt::Loop(_))),
            "expected one-shot loop with early break to fold into structured If/Else, got {body:?}"
        );
        assert!(
            matches!(body.get(1), Some(Stmt::If(_, _, else_b)) if !else_b.is_empty()),
            "expected tail folded into else branch, got {body:?}"
        );
    }

    #[test]
    fn folds_inlined_single_assign_temp_and_fast_math_identities() {
        let mut m = IrModule::default();
        let mut f = IrFunction::new("entry".into(), TY_VOID);
        let u = m.global(IrGlobalKind::Io(IrIo::Uniform), LiveId(1), TY_F32);
        let out = m.global(IrGlobalKind::VertexPosition, LiveId(2), TY_F32);
        let p = f.local(LiveId(0), 0, TY_F32, false, LocalKind::Temp);
        let r = f.local(LiveId(0), 0, TY_F32, true, LocalKind::Temp);
        let u_e = f.expr(ExprKind::Global(u), TY_F32);
        let p_e = f.expr(ExprKind::Local(p), TY_F32);
        let one = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
        let zero = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
        let mul = f.expr(ExprKind::Binary(BinOp::Mul, p_e, one), TY_F32);
        let add = f.expr(ExprKind::Binary(BinOp::Add, mul, zero), TY_F32);
        let r_e = f.expr(ExprKind::Local(r), TY_F32);
        let out_e = f.expr(ExprKind::Global(out), TY_F32);
        f.body = vec![
            Stmt::Local(p, u_e),
            Stmt::Local(r, NO_EXPR),
            Stmt::Loop(vec![Stmt::Assign(r_e, add), Stmt::Break]),
            Stmt::Assign(out_e, r_e),
        ];
        m.functions.push(f);
        optimize_entry(&mut m, 0, IrOptOptions { fast_math: true });
        let f = &m.functions[0];
        // Both temp locals (`p` and `r`) + the loop + `* 1.0 + 0.0` collapse into a single `out = u`!
        assert_eq!(f.body.len(), 1, "expected single folded Assign, got {:?}", f.body);
        let Stmt::Assign(_, rhs) = f.body[0] else { panic!("expected Assign") };
        assert!(matches!(f.exprs[rhs as usize].kind, ExprKind::Global(g) if g == u));
    }

    #[test]
    fn preserves_real_loops_with_continue() {
        let mut m = IrModule::default();
        let mut f = IrFunction::new("entry".into(), TY_VOID);
        let cond = f.expr(ExprKind::Global(m.global(IrGlobalKind::Io(IrIo::Uniform), LiveId(1), TY_BOOL)), TY_BOOL);
        f.body = vec![Stmt::Loop(vec![
            Stmt::If(cond, vec![Stmt::Continue], vec![]),
            Stmt::Break,
        ])];
        m.functions.push(f);
        optimize_entry(&mut m, 0, IrOptOptions::default());
        assert!(matches!(m.functions[0].body.as_slice(), [Stmt::Loop(_)]));
    }
}
