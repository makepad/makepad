#![forbid(unsafe_code)]
use super::*;

/// Expression depth at which the reader puts a value in a local.
pub(super) const SPLIT_DEPTH: usize = 128;
/// Deepest expression a consumer may be given. Constants and access chains have
/// no definition to split at, and one definition may add several levels.
const MAX_DEPTH: usize = 512;
/// Deepest path through nested types, or through calls with their blocks and
/// expressions. Layouts and inlining recurse along these.
const MAX_RECURSION: usize = 2560;

// Parents before children, including disconnected components. This handles
// shared expressions without walking every path through the DAG.
fn order(edges: &[Vec<u32>], cycle: &'static str) -> Result<Vec<usize>, &'static str> {
    let mut incoming = vec![0usize; edges.len()];
    for &to in edges.iter().flatten() {
        *incoming.get_mut(to as usize).ok_or("index out of range")? += 1;
    }
    let mut queue: Vec<_> = (0..edges.len()).filter(|&k| incoming[k] == 0).collect();
    let mut pos = 0;
    while let Some(&next) = queue.get(pos) {
        for &to in &edges[next] {
            let count = incoming.get_mut(to as usize).ok_or("invalid edge")?;
            *count -= 1;
            if *count == 0 { queue.push(to as usize); }
        }
        pos += 1;
    }
    if pos != edges.len() { return Err(cycle) }
    Ok(queue)
}

fn require(condition: bool, error: &'static str) -> Result<(), &'static str> {
    if condition { Ok(()) } else { Err(error) }
}

/// Check the arena references and lexical invariants needed by IR consumers.
/// This does not impose a target's resource or execution limits.
pub fn ir_check(m: &IrModule) -> Result<(), String> {
    validate(m).map_err(String::from)
}

pub(super) fn validate(m: &IrModule) -> Result<(), &'static str> {
    let ty = |t: TyId| match m.types.get(t as usize) {
        None => Err("type out of range"),
        Some(IrTy::AbstractInt | IrTy::AbstractFloat) => Err("abstract type"),
        Some(t) => Ok(t),
    };
    let mut types = vec![Vec::new(); m.types.len()];
    for (idx, t) in m.types.iter().enumerate() {
        match t {
            IrTy::Array(elem, _) => { ty(*elem)?; types[idx].push(*elem); }
            IrTy::Struct(s) => {
                let st = m.structs.get(*s as usize).ok_or("struct out of range")?;
                types[idx].extend(st.fields.iter().map(|f| f.ty));
            }
            IrTy::Vec(n, _) => require((2..=4).contains(n), "vector width")?,
            IrTy::Mat(c, r) => require((2..=4).contains(c) && (2..=4).contains(r), "matrix shape")?,
            _ => {}
        }
    }
    for s in &m.structs {
        for field in &s.fields { ty(field.ty)?; }
    }
    let mut depths = vec![1usize; types.len()];
    for k in order(&types, "recursive type")? {
        require(depths[k] <= MAX_RECURSION, "type nesting")?;
        for &t in &types[k] { depths[t as usize] = depths[t as usize].max(depths[k] + 1); }
    }
    for g in &m.globals { ty(g.ty)?; }
    let samplers: HashSet<_> = m.globals.iter().filter_map(|g| match g.kind {
        IrGlobalKind::Sampler(n) => Some(n), _ => None,
    }).collect();
    let mut calls = vec![Vec::new(); m.functions.len()];
    let mut nesting = vec![0usize; m.functions.len()];
    for (fi, f) in m.functions.iter().enumerate() {
        ty(f.ret)?;
        for p in &f.params { ty(p.ty)?; }
        for (k, l) in f.locals.iter().enumerate() {
            ty(l.ty)?;
            require(l.index as usize == k, "local index")?;
        }
        if let Some(entry) = &f.entry {
            for io in entry.inputs.iter().chain(&entry.outputs) { ty(io.ty)?; }
        }
        let expr = |e: ExprId| f.exprs.get(e as usize).ok_or("expression out of range");
        let mut edges = Vec::new();
        for e in &f.exprs {
            ty(e.ty)?;
            let mut args = Vec::new();
            expr_children(&e.kind, &mut args);
            match &e.kind {
                ExprKind::Sample(s) => {
                    expr(s.tex)?;
                    expr(s.coord)?;
                    match s.kind {
                        SampleKind::Grad => { expr(s.dx)?; expr(s.dy)?; }
                        SampleKind::CompareLevel0 => { expr(s.reference)?; }
                        SampleKind::Lod | SampleKind::Bias => { expr(s.lod)?; }
                        _ => {}
                    }
                    require(samplers.contains(&s.sampler)
                        || s.kind == SampleKind::Video, "missing sampler")?;
                    args.retain(|a| *a != NO_EXPR);
                }
                ExprKind::TexLoad(t, c, ..) => {
                    expr(*t)?;
                    expr(*c)?;
                    args.retain(|a| *a != NO_EXPR);
                }
                _ => {}
            }
            for &arg in &args { require(expr(arg)?.ty != TY_VOID, "void operand")?; }
            edges.push(args);
        }
        let sorted = order(&edges, "expression cycle")?;
        let mut places = vec![false; f.exprs.len()];
        for &k in sorted.iter().rev() {
            use ExprKind::*;
            let e = &f.exprs[k];
            let place = |a: ExprId| places.get(a as usize).copied().unwrap_or(false);
            let valid = match &e.kind {
                Lit(IrLit::AbstractFloat(_) | IrLit::AbstractInt(_)) | Error | Range(..) =>
                    return Err("unlowered expression"),
                Local(l) => {
                    require(f.locals.get(*l as usize).is_some_and(|v| v.ty == e.ty), "local reference")?;
                    true
                }
                Global(g) => {
                    let global = m.globals.get(*g as usize).ok_or("global reference")?;
                    require(global.ty == e.ty, "global reference")?;
                    // A uniform can be read through any field/index chain,
                    // but cannot be assigned to or passed as an inout value.
                    !matches!(global.kind, IrGlobalKind::Io(IrIo::Uniform | IrIo::UniformBuffer))
                }
                Param(p) => {
                    require(f.params.get(*p as usize).is_some_and(|v| v.ty == e.ty), "parameter reference")?;
                    false
                }
                Deref(p) => {
                    let Param(n) = expr(*p)?.kind else { return Err("invalid dereference") };
                    require(f.params.get(n as usize).is_some_and(|v| v.inout && v.ty == e.ty), "inout dereference")?;
                    true
                }
                EntryIn(n) | EntryOut(n) => {
                    let entry = f.entry.as_ref().ok_or("entry IO outside entry")?;
                    let out = matches!(e.kind, EntryOut(_));
                    let list = if out { &entry.outputs } else { &entry.inputs };
                    require(list.get(*n as usize).is_some_and(|io| io.ty == e.ty), "entry IO index")?;
                    out
                }
                Field(a, n) => {
                    let IrTy::Struct(s) = ty(expr(*a)?.ty)? else { return Err("field of non-struct") };
                    require(m.structs.get(*s as usize).and_then(|s| s.fields.get(*n as usize))
                        .is_some_and(|field| field.ty == e.ty), "field index")?;
                    place(*a)
                }
                Index(a, index) => {
                    require(matches!(ty(expr(*index)?.ty)?, IrTy::Scalar(s) if s.is_int()), "index type")?;
                    require(match ty(expr(*a)?.ty)? {
                        IrTy::Array(t, _) => e.ty == *t,
                        IrTy::Vec(_, s) => e.ty == s.ty_id(),
                        IrTy::Mat(_, r) => ty(e.ty)? == &IrTy::Vec(*r, IrScalar::F32),
                        _ => false,
                    }, "indexed type")?;
                    place(*a)
                }
                Swizzle(a, lanes, n) => {
                    let IrTy::Vec(w, _) = ty(expr(*a)?.ty)? else { return Err("swizzle of non-vector") };
                    require((1..=4).contains(n) && lanes.iter().take(*n as usize).all(|c| c < w), "swizzle")?;
                    *n == 1 && place(*a)
                }
                AddrOf(a) => { require(place(*a), "address of non-place")?; false }
                Call(target, args) => {
                    let callee = m.functions.get(*target as usize).ok_or("function out of range")?;
                    require(args.len() == callee.params.len() && callee.ret == e.ty && callee.entry.is_none(), "call signature")?;
                    for (&a, p) in args.iter().zip(&callee.params) {
                        require(matches!(expr(a)?.kind, AddrOf(_)) == p.inout && expr(a)?.ty == p.ty, "call argument")?;
                    }
                    calls[fi].push(*target);
                    false
                }
                Builtin(op, args) => {
                    if *op == crate::shader_ir::Builtin::ArrayLength {
                        require(e.ty == TY_U32 && m.array_length_global(f, args).is_some(), "invalid storage array length")?;
                    }
                    for (n, &arg) in args.iter().enumerate() {
                        require(!op.place_arg(n) || place(arg), "builtin needs a place")?;
                    }
                    require(!op.place_arg(args.len()), "missing builtin place")?;
                    false
                }
                DepthClip(..) => {
                    if let Some(callee) = m.function_by_name("depth_clip") { calls[fi].push(callee); }
                    false
                }
                _ => false,
            };
            places[k] = valid;
        }

        // Number statements in lexical order. The scope of a declaration
        // is an interval, so only the extremes of each use set are needed.
        let mut uses = vec![(usize::MAX, 0usize); f.exprs.len()];
        let mut scopes = vec![None; f.locals.len()];
        let mut stack = vec![(f.body.iter(), false, Vec::new())];
        let mut pos = 0;
        // Both arms of an if are on the stack, so this counts up to two per level.
        let mut blocks = 0;
        while let Some((stmts, looping, declared)) = stack.last_mut() {
            pos += 1;
            let Some(s) = stmts.next() else {
                for &l in declared.iter() {
                    let span: &mut (usize, usize) = scopes.get_mut(l).and_then(Option::as_mut).ok_or("scope")?;
                    span.1 = pos;
                }
                stack.pop();
                continue
            };
            let mut mark = |id: ExprId| -> Result<(), &'static str> {
                let range = uses.get_mut(id as usize).ok_or("statement expression")?;
                range.0 = range.0.min(pos);
                range.1 = pos;
                Ok(())
            };
            let mut declare = |l: LocalId| -> Result<usize, &'static str> {
                let slot = scopes.get_mut(l as usize).ok_or("declaration out of range")?;
                require(slot.replace((pos+1, 0)).is_none(), "duplicate declaration")?;
                Ok(l as usize)
            };
            match s {
                Stmt::Local(l, init) => {
                    if *init != NO_EXPR { mark(*init)?; }
                    declared.push(declare(*l)?);
                }
                Stmt::Assign(a, b) | Stmt::CompoundAssign(a, _, b) => {
                    mark(*a)?;
                    mark(*b)?;
                    let dest = match expr(*a)?.kind { ExprKind::Swizzle(base, ..) => base, _ => *a };
                    require(places.get(dest as usize) == Some(&true), "assignment to non-place")?;
                }
                Stmt::Expr(e) => mark(*e)?,
                Stmt::Return(e) => if *e != NO_EXPR { mark(*e)?; },
                Stmt::If(c, a, b) => {
                    mark(*c)?;
                    let inside = *looping;
                    stack.push((b.iter(), inside, Vec::new()));
                    stack.push((a.iter(), inside, Vec::new()));
                }
                Stmt::Loop(body) => stack.push((body.iter(), true, Vec::new())),
                Stmt::For(l, a, b, body) => {
                    mark(*a)?;
                    mark(*b)?;
                    stack.push((body.iter(), true, vec![declare(*l)?]));
                }
                Stmt::Break | Stmt::Continue => require(*looping, "loop exit outside loop")?,
                Stmt::Discard => {}
            }
            blocks = blocks.max(stack.len());
        }
        let mut depths = vec![1usize; f.exprs.len()];
        let mut deepest = 0;
        for k in sorted {
            let (lo, hi) = uses[k];
            if hi == 0 { continue }
            let depth = depths[k];
            require(depth <= MAX_DEPTH, "expression nesting")?;
            deepest = deepest.max(depth);
            if let ExprKind::Local(l) = f.exprs[k].kind {
                require(scopes.get(l as usize).is_some_and(|s| matches!(s, Some((a,b)) if *a <= lo && hi < *b)),
                    "non-dominating local declaration")?;
            }
            for &child in &edges[k] {
                let range = uses.get_mut(child as usize).ok_or("invalid edge")?;
                range.0 = range.0.min(lo);
                range.1 = range.1.max(hi);
                depths[child as usize] = depths[child as usize].max(depth + 1);
            }
        }
        nesting[fi] = blocks + deepest;
    }
    // Callees first, so each function counts the deepest path below it.
    for k in order(&calls, "call cycle")?.into_iter().rev() {
        nesting[k] += calls[k].iter().map(|&c| nesting[c as usize]).max().unwrap_or(0);
        require(nesting[k] <= MAX_RECURSION, "call nesting")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader_ir_inline::inline_entry;

    fn depth(f: &IrFunction) -> usize {
        let mut depths = Vec::new();
        for (e, live) in f.exprs.iter().zip(live_exprs(f)) {
            let mut children = Vec::new();
            expr_children(&e.kind, &mut children);
            let below = children.iter().filter_map(|&c| depths.get(c as usize)).max().copied().unwrap_or(0);
            depths.push(if live { below + 1 } else { 0 });
        }
        depths.into_iter().max().unwrap_or(0)
    }

    fn shader(build: impl FnOnce(&mut SpvBuilder, u32) -> u32) -> Read<SpirvModule> {
        let mut b = SpvBuilder::new();
        let u = b.type_u32();
        let void = b.type_void();
        let signature = b.type_function(void, &[]);
        let [main, label] = [b.id(), b.id()];
        b.entry_point(EXEC_MODEL_GL_COMPUTE, main, "main", &[]);
        b.execution_mode_args(main, EXEC_MODE_LOCAL_SIZE, &[1, 1, 1]);
        spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
        spv_inst(&mut b.functions, OP_LABEL, &[label]);
        let value = build(&mut b, u);
        let ptr = b.type_pointer(SC_PRIVATE, u);
        let zero = b.const_null(u);
        let var = b.global_variable(ptr, SC_PRIVATE, zero);
        spv_inst(&mut b.functions, OP_STORE, &[var, value]);
        spv_inst(&mut b.functions, OP_RETURN, &[]);
        spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
        spirv_to_ir(&b.finish())
    }

    #[test]
    fn long_value_chains_are_split_before_inlining() {
        let mut r = shader(|b, u| {
            let mut x = b.const_u32(7);
            for _ in 0..10_000 {
                let id = b.id();
                spv_inst(&mut b.functions, OP_NOT, &[u, id, x]);
                x = id;
            }
            x
        }).unwrap();
        let f = &r.ir.functions[0];
        let nots = f.exprs.iter().zip(live_exprs(f)).filter(|(e, live)| *live && matches!(e.kind, ExprKind::Unary(..)));
        assert_eq!(nots.count(), 10_000);
        assert!(depth(f) <= SPLIT_DEPTH + 2, "{}", depth(f));
        inline_entry(&mut r.ir, 0, 1 << 18).unwrap();
        assert!(depth(&r.ir.functions[0]) <= SPLIT_DEPTH + 2);
    }

    #[test]
    fn many_cases_with_one_target_stay_shallow() {
        let r = shader(|b, u| {
            let x = b.const_u32(7);
            let selector = b.id();
            spv_inst(&mut b.functions, OP_NOT, &[u, selector, x]);
            let [arm, merge] = [b.id(), b.id()];
            spv_inst(&mut b.functions, OP_SELECTION_MERGE, &[merge, 0]);
            let mut args = vec![selector, merge];
            for k in 0..5000 { args.extend([k, arm]); }
            spv_inst(&mut b.functions, OP_SWITCH, &args);
            spv_inst(&mut b.functions, OP_LABEL, &[arm]);
            spv_inst(&mut b.functions, OP_BRANCH, &[merge]);
            spv_inst(&mut b.functions, OP_LABEL, &[merge]);
            x
        }).unwrap();
        assert!(depth(&r.ir.functions[0]) < 20);
    }

    #[test]
    fn nests_without_a_place_to_split_are_refused() {
        // Null members do not nest, so only the composites count.
        let nested = |levels| shader(|b, u| {
            let (mut ty, mut value) = (u, b.const_u32(7));
            for _ in 0..levels {
                ty = b.intern_type(OP_TYPE_STRUCT, &[ty]);
                value = b.const_composite(ty, &[value]);
            }
            let id = b.id();
            let mut args = vec![u, id, value];
            args.resize(3 + levels, 0);
            spv_inst(&mut b.functions, OP_COMPOSITE_EXTRACT, &args);
            id
        });
        nested(200).unwrap();
        assert!(matches!(nested(600), Err(SpirvReadError::Malformed { what: "expression nesting", .. })));

        let mut m = IrModule::new();
        let mut f = IrFunction::new("main".into(), TY_VOID);
        let mut x = f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
        for _ in 0..10_000 { x = f.expr(ExprKind::Unary(UnOp::BitNot, x), TY_U32); }
        f.body.push(Stmt::Expr(x));
        m.functions.push(f);
        assert_eq!(ir_check(&m).unwrap_err(), "expression nesting");

        let chain = |count: u32| {
            let mut m = IrModule::new();
            for k in 0..count {
                let mut f = IrFunction::new(format!("f{k}"), TY_VOID);
                if k + 1 < count {
                    let call = f.expr(ExprKind::Call(k + 1, vec![]), TY_VOID);
                    f.body.push(Stmt::Expr(call));
                }
                m.functions.push(f);
            }
            m
        };
        let mut calls = chain(500);
        ir_check(&calls).unwrap();
        inline_entry(&mut calls, 0, 1 << 18).unwrap();
        assert_eq!(ir_check(&chain(10_000)).unwrap_err(), "call nesting");
    }
}
