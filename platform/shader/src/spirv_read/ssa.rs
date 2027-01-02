#![forbid(unsafe_code)]
use super::*;

// An epoch ends at a write, an effectful operation or a block boundary.
// Count uses on the decoded DAG, after removing arithmetic guards. Counting
// the guards as real uses would introduce another temporary on every trip.
#[derive(Clone, Copy, Default)]
struct Demand {
    count: usize,
    last: usize,
    definition: Option<(usize, bool)>,
}

impl Demand {
    fn mark(&mut self, epoch: usize) {
        self.last = self.last.max(epoch);
        self.count += 1;
    }
}

impl Func<'_, '_> {
    pub(super) fn materialize(&mut self, edges: &HashMap<(u32, u32), Vec<Stmt>>) -> Read<HashMap<u32, Vec<Stmt>>> {
        let mut uses = vec![Demand::default(); self.f.exprs.len()];
        let mut epoch = 0;
        let mut copies = HashMap::<u32, Vec<(ExprId, bool)>>::new();
        for (&(label, _), stmts) in edges {
            for (n, s) in stmts.iter().enumerate() {
                if let Stmt::Assign(_, v) = s { copies.entry(label).or_default().push((*v, n > 0)); }
            }
        }
        let mut first = true;
        let mut in_entry = HashSet::new();
        let mut stored = HashSet::new();
        for event in &self.events {
            let mut mark = |v: ExprId| {
                if let Some(d) = uses.get_mut(v as usize) { d.mark(epoch); }
            };
            match *event {
                Event::Def(v, effect, _) => {
                    let d = uses.get_mut(v as usize).ok_or(self.flow("missing result"))?;
                    d.definition = Some((epoch, effect));
                    if first { in_entry.insert(v); }
                    if effect { epoch += 1; }
                }
                Event::Statement(ref s) => {
                    match *s {
                        Stmt::Local(_, v) | Stmt::Expr(v) => { stored.insert(v); mark(v); }
                        Stmt::Assign(a, b) => { stored.insert(b); mark(a); mark(b); }
                        _ => return Err(self.flow("unexpected block statement")),
                    }
                    epoch += 1;
                }
                Event::End(label, expr) => {
                    first = false;
                    mark(expr);
                    // Phi assignments on one edge happen simultaneously. A
                    // later RHS must observe the old value of every slot.
                    for &(v, after_store) in copies.get(&label).into_iter().flatten() {
                        if let Some(d) = uses.get_mut(v as usize) {
                            d.mark(epoch + usize::from(after_store));
                        }
                    }
                    epoch += 1;
                }
            }
        }

        let mut save = HashSet::new();
        let mut children = Vec::new();
        for k in (0..uses.len()).rev() {
            let d = uses[k];
            let mut at = d.last;
            if let Some((defined, effect)) = d.definition {
                if d.count == 0 && !effect { continue }
                // Keep a nested call or atomic at its definition. Otherwise
                // the writer can evaluate a sibling load across that effect,
                // forcing another snapshot every time the module is read.
                let nested = effect && d.count != 0 && !stored.contains(&(k as ExprId));
                if nested || d.count > 1 || at > defined + usize::from(effect) {
                    save.insert(k as ExprId);
                }
                if save.contains(&(k as ExprId)) || effect { at = defined; }
            } else if d.count == 0 { continue }
            children.clear();
            expr_children(&self.f.exprs[k].kind, &mut children);
            for &child in &children {
                if child == NO_EXPR { continue }
                if child as usize >= k { return Err(self.flow("non-acyclic expression")) }
                let dep = uses.get_mut(child as usize).ok_or(self.flow("missing operand"))?;
                dep.mark(at);
                if d.definition.is_none() && d.count > 1 { dep.mark(at); }
            }
        }

        // IR consumers walk expressions recursively. Give a long chain of
        // definitions a local every so often. Operands precede their users.
        let mut depths = vec![0usize; uses.len()];
        for (k, d) in uses.iter().enumerate() {
            if d.count == 0 { continue }
            children.clear();
            expr_children(&self.f.exprs[k].kind, &mut children);
            let below = children.iter().filter_map(|&c| depths.get(c as usize)).max().copied().unwrap_or(0);
            if d.definition.is_some() && below >= check::SPLIT_DEPTH { save.insert(k as ExprId); }
            depths[k] = if save.contains(&(k as ExprId)) { 1 } else { below + 1 };
        }

        let mut blocks = HashMap::new();
        let mut code = Vec::new();
        for event in std::mem::take(&mut self.events) {
            match event {
                Event::Def(v, effect, slot) => {
                    if save.remove(&v) {
                        let ty = self.f.ty_of(v);
                        let l = self.local(ty, LocalKind::Temp);
                        let expr = self.f.exprs.get_mut(v as usize).ok_or(SpirvReadError::Flow {
                            function: self.id, what: "missing value",
                        })?;
                        let kind = std::mem::replace(&mut expr.kind, ExprKind::Local(l));
                        let init = if let Some(slot) = slot {
                            let e = self.f.exprs.get_mut(slot as usize).ok_or(SpirvReadError::Flow {
                                function: self.id, what: "missing call initializer",
                            })?;
                            e.kind = kind;
                            slot
                        } else { self.f.expr(kind, ty) };
                        if in_entry.contains(&v) {
                            self.declared.insert(l);
                            code.push(Stmt::Local(l, init));
                        } else {
                            code.push(Stmt::Assign(v, init));
                        }
                    } else if effect && uses.get(v as usize).is_some_and(|d| d.count == 0) {
                        code.push(Stmt::Expr(v));
                    }
                }
                Event::Statement(stmt) => code.push(stmt),
                Event::End(label, _) => {
                    blocks.insert(label, std::mem::take(&mut code));
                }
            }
        }
        Ok(blocks)
    }

    pub(super) fn declarations(&mut self, body: Vec<Stmt>) {
        let mut initial = Vec::new();
        for (k, _) in self.f.locals.iter().enumerate() {
            if !self.declared.contains(&(k as u32)) { initial.push(Stmt::Local(k as u32, NO_EXPR)); }
        }
        initial.extend(body);
        // The binary has no local names. Recognize phi slots again from
        // their null declaration and predecessor stores on the next read.
        let mut writes = vec![0usize; self.f.locals.len()];
        let mut pending = vec![initial.as_slice()];
        while let Some(stmts) = pending.pop() {
            for s in stmts {
                match s {
                    Stmt::Assign(dst, _) => {
                        if let Some(Expr { kind: ExprKind::Local(l), .. }) = self.f.exprs.get(*dst as usize) {
                            if let Some(n) = writes.get_mut(*l as usize) { *n += 1; }
                        }
                    }
                    Stmt::If(_, a, b) => { pending.push(a); pending.push(b); }
                    Stmt::Loop(b) | Stmt::For(_, _, _, b) => pending.push(b),
                    _ => {}
                }
            }
        }
        for s in &initial {
            if let Stmt::Local(l, NO_EXPR) = s {
                if let Some(local) = self.f.locals.get_mut(*l as usize) {
                    local.kind = if writes.get(*l as usize).is_some_and(|&n| n > 1) {
                        LocalKind::Phi
                    } else { LocalKind::Temp };
                }
            }
        }
        self.f.body = initial;
    }
}
