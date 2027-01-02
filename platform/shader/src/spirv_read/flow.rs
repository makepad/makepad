#![forbid(unsafe_code)]

relax_api::option_layouts! {
    (LocalId, ExprId, ExprId),
}

use super::*;

struct Block<'a> {
    end: Inst<'a>,
    condition: ExprId,
    selection: Option<u32>,
    looping: Option<(u32, u32)>,
}

#[derive(Clone, Copy, Default)]
struct Region {
    stop: u32,
    merge: u32,
    cont: u32,
}

type Copies = HashMap<(u32, u32), Vec<Stmt>>;

enum Task {
    Go(u32, u32, Region),
    Open,
    If(ExprId),
    Loop(Option<(LocalId, ExprId, ExprId)>),
}

impl<'a> Reader<'a> {
    pub(super) fn function(&mut self, fi: FuncId, code: &[Inst<'a>]) -> Read<()> {
        let Some((&header, mut instructions)) = code.split_first() else {
            return Err(SpirvReadError::Header("empty function"))
        };
        let id = header.at(1)?;
        let sig = self.def(header, header.at(3)?)?;
        if sig.op != OP_TYPE_FUNCTION || sig.at(1)? != header.at(0)? {
            return Err(header.bad(header.at(3)?, "function type"))
        }
        let target = self.m.functions.get_mut(fi as usize).ok_or(header.bad(id, "function"))?;
        let f = std::mem::replace(target, IrFunction::new(String::new(), TY_VOID));
        let mut cx = Func {
            r: self, fi, f, id, values: HashMap::new(), sampled: HashMap::new(),
            addresses: HashMap::new(), wrappers: HashMap::new(), events: Vec::new(),
            declared: HashSet::new(), unseen: HashSet::new(),
        };
        if cx.f.entry.is_some() && (cx.f.ret != TY_VOID || !sig.rest(2)?.is_empty()) {
            return Err(header.bad(id, "entry signature"))
        }
        // Private storage is initialized once per invocation, never on a helper call.
        if cx.f.entry.is_some() {
            cx.r.expansion = cx.r.expansion.checked_sub(cx.r.private_initializers.len())
                .ok_or(header.unsupported("private initializer expansion exceeds input size"))?;
            for &(g, value) in &cx.r.private_initializers {
                let dst = cx.f.expr(ExprKind::Global(g), TY_U32);
                let src = cx.f.expr(ExprKind::Lit(IrLit::U32(value)), TY_U32);
                cx.events.push(Event::Statement(Stmt::Assign(dst, src)));
            }
        }
        for (n, &param) in sig.rest(2)?.iter().enumerate() {
            let Some((&i, rest)) = instructions.split_first() else { return Err(header.malformed("parameter")) };
            if i.op != OP_FUNCTION_PARAMETER || i.at(0)? != param { return Err(i.bad(param, "parameter type")) }
            i.exact(2)?;
            let inout = cx.r.def(i, param)?.op == OP_TYPE_POINTER;
            let ty = if inout {
                let (sc, elem) = cx.r.pointer(i, param)?;
                if sc != SC_FUNCTION { return Err(i.unsupported("non-function pointer parameter")) }
                cx.r.ty(i, elem)?
            } else { cx.r.ty(i, param)? };
            cx.f.params.push(IrParam { name: name(&format!("p{n}")), ty, shadow: 0, inout });
            let p = cx.f.expr(ExprKind::Param(n as u32), ty);
            let value = if inout { cx.f.expr(ExprKind::Deref(p), ty) } else { p };
            cx.values.insert(i.at(1)?, value);
            instructions = rest;
        }
        cx.blocks(instructions)?;
        let target = cx.r.m.functions.get_mut(fi as usize).ok_or(header.bad(id, "function"))?;
        *target = cx.f;
        Ok(())
    }
}

impl<'a> Func<'_, 'a> {
    fn blocks(&mut self, mut stream: &[Inst<'a>]) -> Read<()> {
        let mut graph = HashMap::new();
        let mut edges = HashSet::new();
        let mut phis = Vec::new();
        let mut phi_blocks = HashMap::new();
        let mut folded = HashMap::new();
        let mut entry = 0;
        while let Some((&label, rest)) = stream.split_first() {
            if label.op != OP_LABEL { return Err(self.flow("expected block label")) }
            label.exact(1)?;
            let start = label.at(0)?;
            let mut active = start;
            if entry == 0 { entry = start; }
            stream = rest;
            let mut prefix = true;
            let mut selection = None;
            let mut looping = None;
            loop {
                let Some((&i, rest)) = stream.split_first() else { return Err(self.flow("unterminated block")) };
                if (looping.is_some() || selection.is_some()) && !matches!(i.op, OP_BRANCH..=OP_SWITCH) {
                    return Err(self.flow("merge without branch"))
                }
                if matches!(i.op, OP_CONVERT_PTR_TO_U | OP_U_GREATER_THAN_EQUAL | OP_I_ADD | OP_U_CONVERT) {
                    let (count, merge) = self.special_sequence(stream, active)?;
                    if count != 0 {
                        if merge != 0 { active = merge; }
                        stream = stream.get(count..).ok_or(i.malformed("instruction sequence"))?;
                        prefix = false;
                        continue
                    }
                }
                stream = rest;
                match i.op {
                    OP_PHI if prefix => {
                        let ty = self.r.ty(i, i.at(0)?)?;
                        let l = self.local(ty, LocalKind::Phi);
                        let v = self.f.expr(ExprKind::Local(l), ty);
                        self.values.insert(i.at(1)?, v);
                        phi_blocks.insert(i.at(1)?, start);
                        phis.push((start, i, v));
                        continue
                    }
                    OP_PHI => return Err(self.flow("phi after ordinary instruction")),
                    OP_LOOP_MERGE => {
                        i.at(2)?;
                        looping = Some((i.at(0)?, i.at(1)?));
                    }
                    OP_SELECTION_MERGE => {
                        i.exact(2)?;
                        selection = Some(i.at(0)?);
                    }
                    OP_BRANCH..=OP_UNREACHABLE | OP_TERMINATE_INVOCATION => {
                        if active != start { folded.insert(active, start); }
                        let mut condition = NO_EXPR;
                        let mut edge = |target| { edges.insert((start, target)); };
                        match i.op {
                            OP_BRANCH => { i.exact(1)?; edge(i.at(0)?); }
                            OP_BRANCH_CONDITIONAL => {
                                condition = self.val(i, i.at(0)?)?;
                                if self.f.ty_of(condition) != TY_BOOL { return Err(i.malformed("branch condition")) }
                                edge(i.at(1)?);
                                edge(i.at(2)?);
                            }
                            OP_SWITCH => {
                                condition = self.val(i, i.at(0)?)?;
                                if !matches!(self.f.ty_of(condition), TY_I32 | TY_U32) { return Err(i.unsupported("switch type")) }
                                edge(i.at(1)?);
                                let cases = i.rest(2)?.chunks_exact(2);
                                if !cases.remainder().is_empty() { return Err(i.malformed("switch operands")) }
                                for pair in cases {
                                    let &[_, dest] = pair else { return Err(i.malformed("switch case")) };
                                    edge(dest);
                                }
                            }
                            OP_RETURN_VALUE => {
                                i.exact(1)?;
                                condition = self.val(i, i.at(0)?)?;
                                if self.f.ty_of(condition) != self.f.ret { return Err(i.malformed("return type")) }
                            }
                            OP_RETURN if self.f.ret != TY_VOID => return Err(i.malformed("missing return value")),
                            _ => i.exact(0)?,
                        }
                        self.events.push(Event::End(start, condition));
                        graph.insert(start, Block { end: i, condition, selection, looping });
                        break
                    }
                    _ => self.instruction(i, start == entry)?,
                }
                prefix = false;
            }
        }
        if entry == 0 { return Err(self.flow("missing entry block")) }
        let mut copies = Copies::new();
        let mut predecessors = HashMap::<u32, usize>::new();
        for &(_, to) in &edges {
            if !graph.contains_key(&to) { return Err(self.flow("branch outside function")) }
            *predecessors.entry(to).or_default() += 1;
        }
        for (target, i, dst) in phis {
            let mut seen = HashSet::new();
            let pairs = i.rest(2)?.chunks_exact(2);
            if pairs.len() == 0 || !pairs.remainder().is_empty() { return Err(i.malformed("phi operands")) }
            for pair in pairs {
                let &[source, from] = pair else { return Err(i.malformed("phi operand")) };
                let from = folded.get(&from).copied().unwrap_or(from);
                if !edges.contains(&(from, target)) || !seen.insert(from) {
                    return Err(self.flow("invalid phi predecessor"))
                }
                if phi_blocks.get(&source) == Some(&target) { return Err(self.flow("cyclic phi")) }
                let pred = graph.get(&from).ok_or(i.bad(from, "missing phi predecessor"))?;
                if self.r.def(i, source)?.word >= pred.end.word {
                    return Err(i.bad(source, "phi value not available at end of predecessor"))
                }
                let rhs = self.val(i, source)?;
                if self.f.ty_of(rhs) != self.f.ty_of(dst) { return Err(i.bad(source, "phi type")) }
                copies.entry((from, target)).or_default().push(Stmt::Assign(dst, rhs));
            }
            if predecessors.get(&target) != Some(&seen.len()) { return Err(self.flow("incomplete phi")) }
        }
        let code = self.materialize(&copies)?;
        self.structure(entry, graph, code, copies)
    }

    fn counted(&self, out: &mut Vec<Stmt>, condition: ExprId, step: &mut Vec<Stmt>) -> Option<(LocalId, ExprId, ExprId)> {
        let kind = |v: ExprId| self.f.exprs.get(v as usize).map(|e| &e.kind);
        let ExprKind::Binary(BinOp::Lt, var, bound) = *kind(condition)? else { return None };
        let ExprKind::Local(l) = *kind(var)? else { return None };
        if !matches!(kind(bound)?, ExprKind::Lit(_) | ExprKind::Param(_)) { return None }
        let &[Stmt::Assign(dst, add)] = step.as_slice() else { return None };
        let ExprKind::Binary(BinOp::Add, cur, one) = *kind(add)? else { return None };
        if !matches!(kind(dst)?, ExprKind::Local(k) if *k == l)
            || !matches!(kind(cur)?, ExprKind::Local(k) if *k == l)
            || !matches!(kind(one)?, ExprKind::Lit(IrLit::I32(1) | IrLit::U32(1))) { return None }
        let &Stmt::Local(k, start) = out.last()? else { return None };
        if k != l || start == NO_EXPR { return None }
        out.pop();
        step.clear();
        Some((l, start, bound))
    }

    fn structure(&mut self, entry: u32, mut graph: HashMap<u32, Block<'a>>,
        mut code: HashMap<u32, Vec<Stmt>>, mut copies: Copies) -> Read<()> {
        use Task::*;
        let mut work = vec![Go(0, entry, Region::default())];
        let mut lists = vec![Vec::new()];
        let mut continuing = HashMap::<u32, Vec<Stmt>>::new();
        while let Some(task) = work.pop() {
            // The IR owns nested statement vectors (including recursive Drop).
            // Respect the SPIR-V structured control-flow nesting limit.
            if lists.len() > 1024 { return Err(self.flow("control flow nesting")) }
            let missing = || SpirvReadError::Flow { function: self.id, what: "unbalanced control flow" };
            match task {
                Open => lists.push(Vec::new()),
                If(c) => {
                    let no = lists.pop().ok_or_else(missing)?;
                    let yes = lists.pop().ok_or_else(missing)?;
                    lists.last_mut().ok_or_else(missing)?.push(Stmt::If(c, yes, no));
                }
                Loop(counted) => {
                    let body = lists.pop().ok_or_else(missing)?;
                    let s = match counted {
                        Some((l, start, bound)) => Stmt::For(l, start, bound, body),
                        None => Stmt::Loop(body),
                    };
                    lists.last_mut().ok_or_else(missing)?.push(s);
                }
                Go(from, target, region) => {
                    let out = lists.last_mut().ok_or_else(missing)?;
                    if let Some(mut stores) = copies.remove(&(from, target)) { out.append(&mut stores); }
                    if target == 0 { return Err(self.flow("zero branch target")) }
                    if target == region.stop { continue }
                    if target == region.merge { out.push(Stmt::Break); continue }
                    if target == region.cont {
                        let step = continuing.get(&target).ok_or(self.flow("missing continue block"))?;
                        self.r.expansion = self.r.expansion.checked_sub(step.len()).ok_or(self.flow("continue expansion"))?;
                        out.extend_from_slice(step);
                        out.push(Stmt::Continue);
                        continue
                    }
                    let b = graph.remove(&target).ok_or(self.flow("unstructured or repeated block"))?;
                    let i = b.end;
                    let mut stmts = code.remove(&target).ok_or(self.flow("missing block"))?;
                    if let Some((merge, cont)) = b.looping {
                        let cb = graph.remove(&cont).ok_or(self.flow("invalid continue block"))?;
                        if cb.end.op != OP_BRANCH || cb.end.at(0)? != target || cb.looping.is_some() || cb.selection.is_some() {
                            return Err(self.flow("non-linear continue block"))
                        }
                        let mut step = code.remove(&cont).ok_or(self.flow("missing continue block"))?;
                        if let Some(mut stores) = copies.remove(&(cont, target)) { step.append(&mut stores); }
                        let counted = if stmts.is_empty() && i.op == OP_BRANCH_CONDITIONAL && i.at(2)? == merge {
                            self.counted(out, b.condition, &mut step)
                        } else { None };
                        continuing.insert(cont, step);
                        let body = match i.op {
                            OP_BRANCH => i.at(0)?,
                            OP_BRANCH_CONDITIONAL => {
                                let (yes, no) = (i.at(1)?, i.at(2)?);
                                if yes != merge && no != merge { return Err(self.flow("loop condition without exit")) }
                                if counted.is_none() {
                                    let c = if yes == merge { b.condition }
                                        else { self.f.expr(ExprKind::Unary(UnOp::Not, b.condition), TY_BOOL) };
                                    let mut leave = copies.remove(&(target, merge)).unwrap_or_default();
                                    leave.push(Stmt::Break);
                                    stmts.push(Stmt::If(c, leave, vec![]));
                                }
                                if yes == merge { no } else { yes }
                            }
                            _ => return Err(self.flow("loop terminator")),
                        };
                        work.push(Go(0, merge, region));
                        work.push(Loop(counted));
                        work.push(Go(target, body, Region { stop: 0, merge, cont }));
                        lists.push(stmts);
                        continue
                    }
                    out.append(&mut stmts);
                    if let Some(merge) = b.selection {
                        work.push(Go(0, merge, region));
                        let arm = Region { stop: merge, ..region };
                        match i.op {
                            OP_BRANCH_CONDITIONAL => {
                                work.extend([If(b.condition), Go(target, i.at(2)?, arm), Open,
                                    Go(target, i.at(1)?, arm), Open]);
                            }
                            OP_SWITCH => {
                                let ty = self.f.ty_of(b.condition);
                                let l = self.local(ty, LocalKind::Temp);
                                let selector = self.f.expr(ExprKind::Local(l), ty);
                                out.push(Stmt::Assign(selector, b.condition));
                                let cases = i.rest(2)?.chunks_exact(2);
                                let default = i.at(1)?;
                                let mut arms: Vec<(u32, Vec<ExprId>)> = Vec::new();
                                let mut by_label = HashMap::<u32, usize>::new();
                                let mut literals = HashSet::new();
                                for pair in cases {
                                    let &[x, label] = pair else { return Err(i.malformed("switch operand")) };
                                    if !literals.insert(x) { return Err(i.malformed("duplicate switch literal")) }
                                    if label == default { continue }
                                    let lit = if ty == TY_I32 { IrLit::I32(x as i32) } else { IrLit::U32(x) };
                                    let v = self.f.expr(ExprKind::Lit(lit), ty);
                                    let c = self.f.expr(ExprKind::Binary(BinOp::Eq, selector, v), TY_BOOL);
                                    if let Some(&n) = by_label.get(&label) {
                                        arms.get_mut(n).ok_or(i.malformed("switch arm"))?.1.push(c);
                                    } else {
                                        by_label.insert(label, arms.len());
                                        arms.push((label, vec![c]));
                                    }
                                }
                                for (_, cases) in &mut arms {
                                    // Pair neighbours, so many cases stay a shallow tree.
                                    while cases.len() > 1 {
                                        *cases = cases.chunks(2).map(|pair| match *pair {
                                            [a, b] => self.f.expr(ExprKind::Binary(BinOp::LogicOr, a, b), TY_BOOL),
                                            _ => pair[0],
                                        }).collect();
                                    }
                                    work.extend(cases.iter().map(|&c| If(c)));
                                }
                                work.push(Go(target, default, arm));
                                for (label, _) in arms.into_iter().rev() {
                                    work.extend([Open, Go(target, label, arm), Open]);
                                }
                            }
                            _ => return Err(self.flow("selection terminator")),
                        }
                        continue
                    }
                    match i.op {
                        OP_BRANCH => work.push(Go(target, i.at(0)?, region)),
                        OP_BRANCH_CONDITIONAL if region.merge != 0 => {
                            let (yes, no) = (i.at(1)?, i.at(2)?);
                            if ![yes, no].iter().any(|&v| v == region.merge || v == region.cont) {
                                return Err(self.flow("missing selection merge"))
                            }
                            work.extend([If(b.condition), Go(target, no, region), Open, Go(target, yes, region), Open]);
                        }
                        OP_RETURN | OP_RETURN_VALUE => out.push(Stmt::Return(b.condition)),
                        OP_KILL | OP_TERMINATE_INVOCATION => out.push(Stmt::Discard),
                        OP_UNREACHABLE => {}
                        _ => return Err(self.flow("missing merge")),
                    }
                }
            }
        }
        if !graph.is_empty() || !copies.is_empty() { return Err(self.flow("unvisited block or phi edge")) }
        self.declarations(lists.pop().ok_or(self.flow("missing body"))?);
        Ok(())
    }
}
