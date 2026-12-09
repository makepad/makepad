//! Function declaration instantiation and bytecode construction.

use super::*;

fn declared_function_stmt(ast: &Ast, mut s: StmtId) -> Option<(StmtId, FuncNodeId)> {
    loop {
        match ast.stmt(s) {
            Stmt::Labeled(_, body) => s = *body,
            Stmt::FuncDecl(f) => return Some((s, *f)),
            _ => return None,
        }
    }
}

/// Annex B.3.3: the plain function declarations nested in blocks of `stmts`
/// (a function or script body) that also get a function-scoped `var`. One
/// qualifies when a `var` of its name would hoist without an early error:
/// no enclosing block, loop head or destructured catch parameter declares
/// the name lexically, and `enclosing` (the body's own `let`/`const`/`class`
/// names) does not hold it.
fn collect_annex_b_functions(ast: &Ast, stmts: &[StmtId], enclosing: &mut Vec<Atom>, nested: bool, out: &mut Vec<(StmtId, Atom)>) {
    let mark = enclosing.len();
    if nested {
        // This block's own `let`/`const`/`class` names shadow its functions;
        // its functions shadow those of deeper blocks.
        for (n, k) in lexical_decls(ast, stmts) {
            if k != BindingKind::Function {
                enclosing.push(n);
            }
        }
        for &s in stmts {
            if let Some((fn_stmt, f)) = declared_function_stmt(ast, s) {
                let node = ast.func(f);
                if let Some(name) = node.name.filter(|n| !node.is_async && !node.is_generator && !enclosing.contains(n)) {
                    out.push((fn_stmt, name));
                }
            }
        }
        for (n, k) in lexical_decls(ast, stmts) {
            if k == BindingKind::Function {
                enclosing.push(n);
            }
        }
    }
    for &s in stmts {
        collect_annex_b_stmt(ast, s, enclosing, out);
    }
    enclosing.truncate(mark);
}

fn collect_annex_b_stmt(ast: &Ast, s: StmtId, enclosing: &mut Vec<Atom>, out: &mut Vec<(StmtId, Atom)>) {
    let mark = enclosing.len();
    let lexical_head = |head: &ForInHead, enclosing: &mut Vec<Atom>| {
        match head {
            ForInHead::Decl(kind, p) if *kind != VarKind::Var => p.names(enclosing),
            _ => {}
        }
    };
    match ast.stmt(s) {
        Stmt::Block(list) => collect_annex_b_functions(ast, list, enclosing, true, out),
        Stmt::If(..) => {
            let mut cur = s;
            while let Stmt::If(_, then, other) = *ast.stmt(cur) {
                collect_annex_b_stmt(ast, then, enclosing, out);
                let Some(next) = other else { break };
                cur = next;
                if !matches!(ast.stmt(cur), Stmt::If(..)) {
                    collect_annex_b_stmt(ast, cur, enclosing, out);
                    break;
                }
            }
        }
        Stmt::While(_, body) | Stmt::DoWhile(body, _) | Stmt::Labeled(_, body) | Stmt::With(_, body) => {
            collect_annex_b_stmt(ast, *body, enclosing, out)
        }
        Stmt::For { init, body, .. } => {
            if let Some(ForInit::Decl(d)) = init {
                match ast.stmt(*d) {
                    Stmt::VarDecl(kind, decls) if *kind != VarKind::Var => decls.iter().for_each(|(p, _)| p.names(enclosing)),
                    _ => {}
                }
            }
            collect_annex_b_stmt(ast, *body, enclosing, out);
        }
        Stmt::ForIn { head, body, .. } | Stmt::ForOf { head, body, .. } => {
            lexical_head(head, enclosing);
            collect_annex_b_stmt(ast, *body, enclosing, out);
        }
        Stmt::Try { block, param, handler, finalizer } => {
            collect_annex_b_stmt(ast, *block, enclosing, out);
            if let Some(h) = handler {
                if let Some(p) = param.as_ref().filter(|p| p.name().is_none()) {
                    p.names(enclosing);
                }
                collect_annex_b_stmt(ast, *h, enclosing, out);
                enclosing.truncate(mark);
            }
            if let Some(f) = finalizer {
                collect_annex_b_stmt(ast, *f, enclosing, out);
            }
        }
        Stmt::Switch(_, cases) => {
            let all: Vec<StmtId> = cases.iter().flat_map(|c| c.body.iter().copied()).collect();
            collect_annex_b_functions(ast, &all, enclosing, true, out);
        }
        _ => {}
    }
    enclosing.truncate(mark);
}

impl Compiler<'_> {
    /// Compiles one function node. `self_binding` gives a named function
    /// expression its own name, in a scope around its parameters and body.
    pub(super) fn function(&mut self, id: FuncNodeId, name_hint: Option<Atom>, self_binding: bool) -> CResult<FuncId> {
        if self.lazy_root.is_some() && self.fns.len() == 1 {
            // A child of a deferred compile keeps the id it already has.
            return self.replay_kid(id);
        }
        let ast = self.ast;
        let node = ast.func(id);
        let dynamic_outer = self.chain.has_dynamic_envs();
        let is_script = node.kind == FuncKind::Script;
        let is_module = node.kind == FuncKind::Module;
        let in_function = match node.kind {
            FuncKind::Module => false,
            FuncKind::Script => matches!(self.mode, CompileMode::DirectEval(site) if site.in_function),
            FuncKind::Arrow => self.fns.last().is_some_and(|f| f.in_function),
            _ => true,
        };
        let allow_super_call = match node.kind {
            FuncKind::DerivedConstructor => true,
            FuncKind::Arrow => self.fns.last().is_some_and(|f| f.allow_super_call),
            FuncKind::Script => matches!(self.mode, CompileMode::DirectEval(site) if site.allow_super_call),
            _ => false,
        };
        let class_initializer = match node.kind {
            FuncKind::Arrow => self.fns.last().is_some_and(|f| f.class_initializer),
            FuncKind::Script => matches!(self.mode, CompileMode::DirectEval(site) if site.class_initializer),
            _ => node.class_initializer,
        };
        let (in_function, allow_super_call, class_initializer) = match &self.lazy_root {
            Some(root) if self.fns.is_empty() => root.context(),
            _ => (in_function, allow_super_call, class_initializer),
        };
        let simple = node.params.iter().all(|p| p.name().is_some());
        let has_nfe_scope = self_binding && node.name.is_some();
        self.fns.push(FnState {
            class_initializer,
            binding_params: true,
            is_generator: node.is_generator,
            async_generator: node.is_async && node.is_generator,
            is_async: node.is_async,
            allow_super_call,
            is_derived_ctor: node.kind == FuncKind::DerivedConstructor,
            template_sites: Vec::new(),
            eval_sites: Vec::new(),
            dynamic_vars: Vec::new(),
            in_function,
            strict: node.strict,
            is_arrow: node.kind == FuncKind::Arrow,
            this_slot: None,
            ops: Vec::new(),
            ic_atoms: Vec::new(),
            consts: Vec::new(),
            str_consts: HashMap::new(),
            children: Vec::new(),
            line_table: Vec::new(),
            callees: Vec::new(),
            callee_pool: String::new(),
            callee_source: None,
            has_source_span: matches!(ast.func_source(id), Some(FnSource::Span { .. })),
            line: 0,
            control: Vec::new(),
            completion: None,
            body_scope_depth: 1 + usize::from(has_nfe_scope) + usize::from(!simple),
            annex_b_fns: HashSet::new(),
            strict_ranges: Vec::new(),
            using: Vec::new(),
            dynamic: false,
            kids: Vec::new(),
        });
        let saved_labels = std::mem::take(&mut self.labels);
        self.chain.push_func();
        if let Some(root) = self.lazy_root.as_ref().filter(|_| self.fns.len() == 1) {
            self.chain.seed_upvalues(&root.body.seed, &root.stub.upvalue_descs);
        }
        if is_script {
            if let CompileMode::DirectEval(site) = self.mode {
                self.chain.seed_eval(site);
            }
        } else if is_module {
            if let CompileMode::Module(_, bindings) = self.mode { self.chain.seed_module(bindings); }
        }
        self.set_line(node.line);
        if let (true, Some(name)) = (has_nfe_scope, node.name) {
            // The function's own name lives in a scope of its own, outside
            // the parameters (kept at their argument slots) and the body,
            // which may shadow it.
            self.push_scope();
            self.chain.reserve_slots(node.params.len() as u16);
            let slot = self.declare(name, BindingKind::FuncName)?;
            self.emit(Op::PushClosure);
            self.emit(Op::SetLocal(slot));
            self.emit(Op::Pop);
        }
        self.push_scope();
        self.emit(Op::CheckFuel);
        if simple {
            for (i, p) in node.params.iter().enumerate() {
                let name = p.name().unwrap();
                if has_nfe_scope {
                    self.chain.declare_at(name, BindingKind::Param, i as u16);
                } else {
                    self.declare(name, BindingKind::Param)?;
                }
            }
        } else {
            if !has_nfe_scope {
                for _ in &node.params {
                    self.temp()?;
                }
            }
            for p in &node.params {
                self.declare_pattern(p, BindingKind::Let)?;
            }
        }
        let inherited_receiver = is_script
            && matches!(self.mode, CompileMode::DirectEval(_))
            && matches!(self.chain.resolve_static(Atom::THIS), Resolved::Upvalue { .. });
        if !inherited_receiver
            && (node.kind == FuncKind::DerivedConstructor
                || (node.has_direct_eval() && !is_script && node.kind != FuncKind::Arrow)
                || (node.captures_receiver && node.kind != FuncKind::Arrow))
        {
            let this = self.declare(Atom::THIS, BindingKind::Var)?;
            self.f().this_slot = Some(this);
            self.emit(Op::PushThisRaw);
            self.emit(Op::SetLocal(this));
            self.emit(Op::Pop);
            let target = self.declare(Atom::NEW_TARGET, BindingKind::Var)?;
            self.emit(Op::PushNewTarget);
            self.emit(Op::SetLocal(target));
            self.emit(Op::Pop);
        }
        if !node.strict && !is_script && (if simple { node.has_direct_eval() } else { node.param_has_direct_eval }) {
            let env_slot = self.temp()?;
            self.f().dynamic = true;
            self.chain.set_dynamic_env(env_slot, false);
            self.emit(Op::InitEvalEnv(env_slot));
        }
        if node.kind == FuncKind::DerivedConstructor {
            let slot = self.declare(Atom::ACTIVE_CTOR, BindingKind::Var)?;
            self.emit(Op::PushClosure);
            self.emit(Op::SetLocal(slot));
            self.emit(Op::Pop);
        } else if node.kind == FuncKind::ClassConstructor {
            self.emit(Op::PushThisRaw);
            self.emit(Op::PushClosure);
            self.emit(Op::InitInstanceFields);
            self.emit(Op::Pop);
        }
        let has_arguments = !class_initializer
            && !is_script && !is_module
            && node.uses_arguments
            && node.kind != FuncKind::Arrow
            && self.chain.declared_here(Atom::ARGUMENTS).is_none();
        let mut mapped_params = Vec::new();
        if has_arguments {
            if !node.strict && simple {
                // A repeated parameter name maps only its last occurrence.
                for (i, p) in node.params.iter().enumerate() {
                    if node.params[i + 1..].iter().all(|q| q.name() != p.name()) {
                        mapped_params.push(i as u16);
                    }
                }
            }
            let slot = self.declare(Atom::ARGUMENTS, if simple { BindingKind::Var } else { BindingKind::Let })?;
            self.emit(Op::BuildArguments(node.strict || !simple));
            self.emit(Op::SetLocal(slot));
            self.emit(Op::Pop);
            self.chain.mark_initialized(Atom::ARGUMENTS);
        }
        let mut param_names = Vec::new();
        if !simple {
            for (i, p) in node.params.iter().enumerate() {
                p.names(&mut param_names);
                if matches!(p, Pattern::Rest(_)) {
                    self.emit(Op::RestArgs(i as u16));
                } else {
                    self.emit(Op::GetLocal(i as u16));
                }
                self.bind_pattern(p, Some(VarKind::Let))?;
            }
            self.push_scope();
            for (name, kind) in lexical_decls(ast, &node.body) {
                if kind.is_lexical() && param_names.contains(&name) {
                    return self.err(format!("Identifier '{}' has already been declared", self.atoms.to_rc(name)));
                }
            }
        } else {
            for p in &node.params {
                p.names(&mut param_names);
            }
        }
        let mut annex_b = Vec::new();
        if !node.strict && !is_module {
            let mut top_lex: Vec<Atom> =
                lexical_decls(ast, &node.body).into_iter().filter(|(_, k)| k.is_lexical()).map(|(n, _)| n).collect();
            collect_annex_b_functions(ast, &node.body, &mut top_lex, false, &mut annex_b);
            // Annex B §B.3.2.1 + §10.2.11 step 22.f: when `argumentsObjectNeeded`
            // is true, `"arguments"` is appended to `parameterNames`, so block
            // `function arguments()` is NOT hoisted to the function's var scope.
            let top_has_fn_arguments = node.body.iter().any(|&s| {
                crate::scope::declared_function(ast, s)
                    .is_some_and(|f| ast.func(f).name == Some(Atom::ARGUMENTS))
            });
            let arguments_object_needed = !class_initializer
                && !is_script
                && !is_module
                && node.kind != FuncKind::Arrow
                && !param_names.contains(&Atom::ARGUMENTS)
                && (!simple || !top_has_fn_arguments);
            annex_b.retain(|(_, name)| {
                !param_names.contains(name) && (*name != Atom::ARGUMENTS || !arguments_object_needed)
            });
            self.f().annex_b_fns = annex_b.iter().map(|(s, _)| s.0).collect();
        }
        self.f().binding_params = false;
        if is_script {
            for (name, kind) in lexical_decls(ast, &node.body) {
                if kind.is_lexical() && node.var_names.contains(&name) {
                    return self.err(format!("Identifier '{}' has already been declared", self.atoms.to_rc(name)));
                }
            }
            for &v in &node.var_names {
                self.declare_script_var(v, false)?;
            }
            for &(s, name) in &annex_b {
                if !node.var_names.contains(&name) && !self.declare_annex_b_var(name)? {
                    self.f().annex_b_fns.remove(&s.0);
                }
            }
            let slot = self.temp()?;
            self.f().completion = Some(slot);
        } else if !is_module {
            for &v in &node.var_names {
                if self.chain.declared_here(v).is_none() {
                    if !simple && (param_names.contains(&v) || v == Atom::ARGUMENTS && has_arguments) {
                        self.load_ident(v)?;
                        let slot = self.declare(v, BindingKind::Var)?;
                        self.emit(Op::SetLocal(slot));
                        self.emit(Op::Pop);
                    } else {
                        self.declare(v, BindingKind::Var)?;
                    }
                }
            }
            for &(_, name) in &annex_b {
                if name != Atom::ARGUMENTS && self.chain.declared_here(name).is_none() {
                    self.declare(name, BindingKind::Var)?;
                }
            }
            if !simple && !node.strict && node.body_has_direct_eval {
                let slot = self.temp()?;
                self.f().dynamic = true;
                self.chain.set_dynamic_env(slot, false);
                self.emit(Op::InitEvalEnv(slot));
            }
            if node.implicit_super {
                self.emit_super_call(None, node.line)?;
                self.emit(Op::Pop);
            }
        }
        self.hoist(&node.body)?;
        if node.is_generator {
            self.emit(Op::SuspendStart);
        }
        self.stmt_list(&node.body)?;
        match self.f().completion {
            Some(slot) => self.emit(Op::GetLocal(slot)),
            None => self.emit(Op::PushUndefined),
        };
        self.emit(Op::Return);
        self.chain.pop_scope();
        if !simple {
            self.chain.pop_scope();
        }
        if has_nfe_scope {
            self.chain.pop_scope();
        }
        let seed = self.chain.upvalue_names();
        let (local_count, upvalue_descs) = self.chain.pop_func();
        self.labels = saved_labels;
        let mut state = self.fns.pop().expect("function state");
        peephole::optimize(&mut state);
        let name = node.name.or(name_hint).unwrap_or(Atom::EMPTY);
        let name_str = match &self.lazy_root {
            Some(root) if self.fns.is_empty() => root.stub.name_str,
            _ => self.heap.alloc_string(self.atoms.to_rc(name)),
        };
        let dynamic = state.dynamic || !state.eval_sites.is_empty() || !state.dynamic_vars.is_empty();
        let kids = std::mem::take(&mut state.kids);
        let lazy_ctx = crate::lazy::LC_SELF_BINDING * u8::from(self_binding)
            | crate::lazy::LC_IN_FUNCTION * u8::from(in_function)
            | crate::lazy::LC_ALLOW_SUPER_CALL * u8::from(allow_super_call)
            | crate::lazy::LC_CLASS_INITIALIZER * u8::from(class_initializer);
        let source = self.fn_source(id);
        let eval_var_env_upvalue = match self.mode {
            CompileMode::DirectEval(site) if is_script => site.own_eval_env_index.unwrap_or(0),
            _ => 0,
        };
        let gc_atoms = collect_gc_atoms(
            name,
            &state.ops,
            &state.ic_atoms,
            &state.eval_sites,
            &state.dynamic_vars,
        );
        let uses_arguments = (!is_module && node.uses_arguments && node.kind != FuncKind::Arrow)
            || node.params.iter().any(|p| matches!(p, Pattern::Rest(_)));
        let is_eval = is_script && matches!(self.mode, CompileMode::DirectEval(_) | CompileMode::IndirectEval(_));
        let mut flags = 0;
        for (on, bit) in [
            (node.is_generator, crate::bytecode::FN_GENERATOR),
            (node.is_async, crate::bytecode::FN_ASYNC),
            (node.strict, crate::bytecode::FN_STRICT),
            (node.kind == FuncKind::Arrow, crate::bytecode::FN_ARROW),
            (uses_arguments, crate::bytecode::FN_USES_ARGUMENTS),
            (is_eval, crate::bytecode::FN_EVAL),
        ] {
            if on {
                flags |= bit;
            }
        }
        let rare = RareFuncMeta {
            this_slot: if state.is_derived_ctor { state.this_slot } else { None },
            template_sites: state.template_sites.into_boxed_slice(),
            eval_sites: state.eval_sites.into_boxed_slice(),
            dynamic_vars: state.dynamic_vars.into_boxed_slice(),
            mapped_params: mapped_params.into_boxed_slice(),
            strict_ranges: state.strict_ranges.into_boxed_slice(),
            eval_var_env_upvalue,
        };
        let callee_src = state.callee_source.and_then(|i| self.source_ids[i as usize]);
        let cold = ColdFuncMeta {
            source,
            line_table: state.line_table.into_boxed_slice(),
            callee_spans: state.callees.into_boxed_slice(),
            callee_src,
            callee_pool: state.callee_pool.into_boxed_str(),
            module_id: self.module_id,
            rare: None,
            lazy: None,
        };
        let code = FunctionBytecode {
            ops: state.ops.into_boxed_slice(),
            ic_atoms: state.ic_atoms.into_boxed_slice(),
            gc_atoms,
            consts: state.consts.into_boxed_slice(),
            upvalue_descs: upvalue_descs.into_boxed_slice(),
            children: state.children.into_boxed_slice(),
            cold: cold.boxed(rare),
            name,
            name_str,
            source_name: self.source_name,
            formal_length: node
                .params
                .iter()
                .take_while(|p| !matches!(p, Pattern::Default(..) | Pattern::Rest(_)))
                .count() as u16,
            param_count: node.params.len() as u16,
            local_count,
            kind: node.kind,
            flags,
        };
        let shape = lazy::Finished { seed, kids, dynamic: dynamic || dynamic_outer, ctx: lazy_ctx };
        self.finish_function(id, code, shape)
    }

    /// Annex B.3.3: evaluating a hoisted block function declaration copies
    /// the block's binding to the function-scoped `var` of the same name.
    pub(super) fn annex_b_store(&mut self, name: Atom) -> CResult<()> {
        self.load_ident(name)?;
        let depth = self.f().body_scope_depth;
        let hidden = self.chain.hide_from(depth);
        let strict = self.f().strict;
        let r = if self.is_script() {
            match self.mode {
                // A script-level copy is skipped at run time when a global lexical
                // binding took the name (B.3.3.2).
                CompileMode::Script if self.chain.resolve(name) == Resolved::Global => {
                    self.emit(Op::StoreAnnexBGlobal(name));
                    Ok(())
                }
                CompileMode::DirectEval(site) if !strict => {
                    // Annex B.3.3.3: write to the nearest VariableEnvironment,
                    // bypassing any enclosing `with` object environments.
                    let in_var_env = site
                        .bindings
                        .iter()
                        .any(|b| b.name == name && site.envs[..b.env_depth as usize].iter().all(|e| e.is_with));
                    if in_var_env {
                        match self.chain.resolve_static(name) {
                            Resolved::Upvalue { index, .. } => {
                                self.emit(Op::SetUpvalue(index));
                                Ok(())
                            }
                            Resolved::Local { slot, .. } => {
                                self.emit(Op::SetLocal(slot));
                                Ok(())
                            }
                            _ => self.store_ident(name),
                        }
                    } else if site.has_own_eval_env {
                        self.emit(Op::StoreAnnexBEvalVar(name));
                        Ok(())
                    } else {
                        self.emit(Op::SetGlobal(name));
                        Ok(())
                    }
                }
                _ => self.store_ident(name),
            }
        } else {
            self.store_ident(name)
        };
        self.chain.unhide(&hidden);
        r?;
        self.emit(Op::Pop);
        Ok(())
    }
}

/// Collects and deduplicates all non-predefined, non-index `Atom`s referenced by
/// a compiled function so GC marks `FunctionBytecode` without scanning `ops`.
fn collect_gc_atoms(
    name: Atom,
    ops: &[Op],
    ic_atoms: &[Atom],
    eval_sites: &[crate::bytecode::DirectEvalSite],
    dynamic_vars: &[crate::bytecode::DynamicVar],
) -> Box<[Atom]> {
    let mut atoms = Vec::new();
    let mut push = |a: Atom| {
        if a.as_index().is_none() && !crate::atom::AtomTable::is_predefined(a) {
            atoms.push(a);
        }
    };
    push(name);
    for op in ops {
        if let Some(a) = op.atom() {
            push(a);
        }
    }
    for &a in ic_atoms {
        push(a);
    }
    for site in eval_sites {
        for b in &site.bindings {
            push(b.name);
        }
    }
    for var in dynamic_vars {
        push(var.name);
    }
    atoms.sort_unstable_by_key(|a| a.0);
    atoms.dedup();
    atoms.into_boxed_slice()
}
