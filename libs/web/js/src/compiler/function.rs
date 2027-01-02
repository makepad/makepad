//! Function declaration instantiation and bytecode construction.

use super::*;
use crate::scope::collect_annex_b_functions;

impl Compiler<'_> {
    /// Compiles one function node. `self_binding` gives a named function
    /// expression its own name, in a scope around its parameters and body.
    pub(super) fn function(&mut self, id: FuncNodeId, name_hint: Option<Atom>, self_binding: bool) -> CResult<FuncId> {
        let ast = self.ast;
        let code = match &ast.func(id).code {
            FuncCode::Skipped(pre) => self.stub(id, name_hint, pre)?,
            FuncCode::Parsed { .. } => self.parsed_function(id, name_hint, self_binding)?,
        };
        Ok(self.heap.alloc_func(code))
    }

    pub(super) fn parsed_function(&mut self, id: FuncNodeId, name_hint: Option<Atom>, self_binding: bool) -> CResult<FunctionBytecode> {
        let ast = self.ast;
        let node = ast.func(id);
        let (params, body, var_names) = node.parsed();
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
        let simple = params.iter().all(|p| p.name().is_some());
        let has_nfe_scope = self_binding && node.name.is_some();
        self.fns.push(FnState {
            class_initializer,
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
            lazy_arguments: None,
            // A derived constructor's `this` starts uninitialised.
            em: Emitter::new(params.len() as u16, node.kind != FuncKind::DerivedConstructor),
            ic_atoms: Vec::new(),
            children: Vec::new(),
            line_table: Vec::new(),
            callee_pool: String::new(),
            has_callee_source: ast.can_reparse && matches!(ast.func_source(id), Some(FnSource::Span { .. })),
            line: 0,
            control: Vec::new(),
            completion: None,
            body_scope_depth: 1 + usize::from(has_nfe_scope) + usize::from(!simple),
            annex_b_fns: HashSet::new(),
            strict_ranges: Vec::new(),
            using: Vec::new(),
            dynamic: false,
        });
        let saved_labels = std::mem::take(&mut self.labels);
        self.chain.push_func();
        self.chain.set_shared_names(emit::shared_names(ast, node, params, body));
        self.set_line(node.line);
        if let Some(root) = self.lazy_root.as_ref().filter(|_| self.fns.len() == 1) {
            self.chain.seed_upvalues(&root.body.seed, &root.stub.upvalue_descs).map_err(|_| self.upvalue_error())?;
        } else if self.fns.len() > 1 {
            for &name in node.free() {
                self.capture(name)?;
            }
        } else if is_script {
            if let CompileMode::DirectEval(site) = self.mode {
                self.chain.seed_eval(site).map_err(|_| self.upvalue_error())?;
            }
        } else if let CompileMode::DynamicFunction(_, count) = self.mode {
            self.chain.seed_object_scopes(count).map_err(|_| self.upvalue_error())?;
        } else if is_module {
            if let CompileMode::Module(_, bindings) = self.mode { self.chain.seed_module(bindings).map_err(|_| self.upvalue_error())?; }
        }
        let seeded = self.chain.upvalue_count();
        if let (true, Some(name)) = (has_nfe_scope, node.name) {
            // The function's own name lives in a scope of its own, outside
            // the parameters (kept at their argument slots) and the body,
            // which may shadow it.
            self.push_scope();
            self.chain.reserve_slots(params.len() as u16);
            let slot = self.declare(name, BindingKind::FuncName)?;
            self.emit(VOp::PushClosure);
            self.save_local(slot);
        }
        self.push_scope();
        if simple {
            for (i, p) in params.iter().enumerate() {
                let name = p.name().unwrap();
                if has_nfe_scope {
                    self.chain.declare_at(name, BindingKind::Param, i as u16);
                } else {
                    self.declare(name, BindingKind::Param)?;
                }
            }
        } else {
            if !has_nfe_scope {
                for _ in params {
                    self.temp()?;
                }
            }
            for p in params {
                self.declare_pattern(p, BindingKind::Let)?;
            }
        }
        let inherited_receiver = is_script
            && matches!(self.mode, CompileMode::DirectEval(_))
            && matches!(self.resolve_static(Atom::THIS)?, Resolved::Upvalue { .. });
        if !inherited_receiver
            && (node.kind == FuncKind::DerivedConstructor
                || (node.has_direct_eval() && !is_script && node.kind != FuncKind::Arrow)
                || (node.captures_receiver && node.kind != FuncKind::Arrow))
        {
            let this = self.declare(Atom::THIS, BindingKind::Var)?;
            self.f().this_slot = Some(this);
            self.emit(VOp::PushThisRaw);
            self.save_local(this);
            let target = self.declare(Atom::NEW_TARGET, BindingKind::Var)?;
            self.emit(VOp::PushNewTarget);
            self.save_local(target);
        }
        if !node.strict && !is_script && (if simple { node.has_direct_eval() } else { node.param_has_direct_eval }) {
            let env_slot = self.temp()?;
            self.f().dynamic = true;
            self.chain.set_dynamic_env(env_slot, false);
            self.emit(VOp::InitEvalEnv(env_slot));
        }
        if node.kind == FuncKind::DerivedConstructor {
            let slot = self.declare(Atom::ACTIVE_CTOR, BindingKind::Var)?;
            self.emit(VOp::PushClosure);
            self.save_local(slot);
        } else if node.kind == FuncKind::ClassConstructor {
            self.emit(VOp::PushThisRaw);
            self.emit(VOp::PushClosure);
            self.emit(VOp::InitInstanceFields);
            self.emit(VOp::Pop);
        }
        // With simple parameters a body lexical or function declaration of
        // `arguments` takes the place of the implicit binding.
        let decls = if self.is_module_top() { Vec::new() } else { lexical_decls(ast, body) };
        let can_bind_arguments = !class_initializer && !is_script && !is_module && node.kind != FuncKind::Arrow;
        let has_arguments = can_bind_arguments
            && node.uses_arguments
            && self.chain.declared_here(Atom::ARGUMENTS).is_none()
            && (!simple || !decls.iter().any(|&(n, _)| n == Atom::ARGUMENTS));
        let mut mapped_params = Vec::new();
        if has_arguments {
            if !node.strict && simple {
                // A repeated parameter name maps only its last occurrence.
                for (i, p) in params.iter().enumerate() {
                    if params[i + 1..].iter().all(|q| q.name() != p.name()) {
                        mapped_params.push(i as u16);
                    }
                }
            }
            let slot = self.declare(Atom::ARGUMENTS, if simple { BindingKind::Var } else { BindingKind::Let })?;
            if simple && node.forwards_arguments && !node.is_async && !node.is_generator {
                self.f().lazy_arguments = Some(slot);
                self.emit(VOp::LazyArguments(node.strict));
            } else {
                self.emit(VOp::BuildArguments(node.strict || !simple));
            }
            self.save_local(slot);
            self.chain.mark_initialized(Atom::ARGUMENTS);
        }
        let mut param_names = Vec::new();
        for (i, p) in params.iter().enumerate() {
            p.names(&mut param_names);
            if simple {
                continue;
            }
            if matches!(p, Pattern::Rest(_)) {
                self.emit(VOp::RestArgs(i as u16));
            } else {
                self.emit(VOp::GetLocal(i as u16));
            }
            self.bind_pattern(p, Some(VarKind::Let))?;
        }
        if !simple {
            self.push_scope();
        }
        let mut annex_b = Vec::new();
        if !node.strict && !is_module {
            let mut top_lex: Vec<Atom> =
                decls.iter().filter_map(|&(n, k)| k.is_lexical().then_some(n)).collect();
            collect_annex_b_functions(ast, body, &mut top_lex, false, &mut annex_b);
            // Annex B §B.3.2.1 + §10.2.11 step 22.f: when `argumentsObjectNeeded`
            // is true, `"arguments"` is appended to `parameterNames`, so block
            // `function arguments()` is NOT hoisted to the function's var scope.
            let arguments_object_needed = can_bind_arguments
                && !param_names.contains(&Atom::ARGUMENTS)
                && (!simple || !decls.contains(&(Atom::ARGUMENTS, BindingKind::Function)));
            annex_b.retain(|(_, name)| {
                !param_names.contains(name) && (*name != Atom::ARGUMENTS || !arguments_object_needed)
            });
            self.f().annex_b_fns = annex_b.iter().map(|(s, _)| s.0).collect();
        }
        if is_script {
            let mut vars: Option<crate::fast_hash::FastHashSet<Atom>> = None;
            let mut has_var = |name: Atom| {
                vars.get_or_insert_with(|| var_names.iter().copied().collect()).contains(&name)
            };
            for &v in var_names {
                self.declare_script_var(v, false)?;
            }
            for &(s, name) in &annex_b {
                if !has_var(name) && !self.declare_annex_b_var(name)? {
                    self.f().annex_b_fns.remove(&s.0);
                }
            }
            let slot = self.temp()?;
            self.f().completion = Some(slot);
        } else if !is_module {
            for &v in var_names {
                if self.chain.declared_here(v).is_none() {
                    if !simple && (param_names.contains(&v) || v == Atom::ARGUMENTS && has_arguments) {
                        self.load_ident(v)?;
                        let slot = self.declare(v, BindingKind::Var)?;
                        self.save_local(slot);
                    } else {
                        self.declare(v, BindingKind::Var)?;
                    }
                }
            }
            for &(_, name) in &annex_b {
                if self.chain.declared_here(name).is_none() {
                    self.declare(name, BindingKind::Var)?;
                }
            }
            if !simple && !node.strict && node.body_has_direct_eval {
                let slot = self.temp()?;
                self.f().dynamic = true;
                self.chain.set_dynamic_env(slot, false);
                self.emit(VOp::InitEvalEnv(slot));
            }
            if node.implicit_super {
                self.emit_super_call(None, node.line)?;
                self.emit(VOp::Pop);
            }
        }
        self.hoist_decls(body, decls)?;
        if node.is_generator {
            self.emit(VOp::SuspendStart);
        }
        self.stmt_list(body)?;
        match self.f().completion {
            Some(slot) => self.emit(VOp::GetLocal(slot)),
            None => self.emit(VOp::PushUndefined),
        };
        self.emit(VOp::Return);
        self.chain.pop_scope();
        if !simple {
            self.chain.pop_scope();
        }
        if has_nfe_scope {
            self.chain.pop_scope();
        }
        let (local_count, upvalue_descs) = self.chain.pop_func();
        self.labels = saved_labels;
        let mut state = self.fns.pop().expect("function state");
        let encoded = match state.em.encode(local_count) {
            Ok(encoded) => encoded,
            Err(message) => return Err(ParseError { message: message.into(), line: node.line }),
        };
        let name = node.name.or(name_hint).unwrap_or(Atom::EMPTY);
        let name_str = match &self.lazy_root {
            Some(root) if self.fns.is_empty() => root.stub.name_str,
            _ => self.heap.alloc_string(self.atoms.to_rc(name)),
        };
        let dynamic = state.dynamic || !state.eval_sites.is_empty() || !state.dynamic_vars.is_empty();
        // A direct eval can capture every visible binding. With and eval
        // environments also have unnamed upvalues outside the static list.
        if dynamic {
            if let Some(parent) = self.fns.last_mut() {
                parent.dynamic = true;
            }
        } else {
            debug_assert_eq!(upvalue_descs.len(), seeded, "missing free name in function at line {}", node.line);
        }
        let source = self.fn_source(id);
        let eval_var_env_upvalue = match self.mode {
            CompileMode::DirectEval(site) if is_script => site.own_eval_env_index.unwrap_or(0),
            _ => 0,
        };
        let gc_atoms = crate::bytecode::collect_gc_atoms(
            name, &state.em.cold_atoms, &state.ic_atoms, state.em.global_decls.iter().flatten(),
            &state.eval_sites, &state.dynamic_vars,
        );
        let param_count = params.len() as u16;
        // A child can write a captured parameter even if this body only reads it.
        let mutates_param = dynamic || (param_count != 0 && (
            state.em.mutates_param || state.children.iter().any(|&child| {
                self.heap.func(child).upvalue_descs.iter().any(|u| u.is_local && u.index < param_count)
            })
        ));
        let em = &mut state.em;
        let pc = |i: u32| encoded.first[i as usize];
        let eval_pcs = em.eval_sites.iter().map(|&(i, site)| (encoded.last_word(i), site)).collect();
        let callees: Box<[(u32, u32, u32)]> = em.callees.iter().map(|&(i, a, b)| (encoded.last_word(i), a, b)).collect();
        let strict_ranges = state.strict_ranges.iter().map(|&(lo, hi)| (pc(lo), pc(hi))).collect();
        let line_table = state.line_table.iter().map(|&(i, line)| (pc(i), line)).collect();
        let is_eval = is_script && matches!(self.mode, CompileMode::DirectEval(_) | CompileMode::IndirectEval(_));
        let mut flags = node.bytecode_flags(matches!(params.last(), Some(Pattern::Rest(_))))
            | crate::bytecode::FN_MUTATES_PARAM * u8::from(mutates_param)
            | crate::bytecode::FN_EVAL * u8::from(is_eval);
        let mut call = 0;
        if state.lazy_arguments.is_some() {
            flags &= !crate::bytecode::FN_USES_ARGUMENTS;
            call |= crate::bytecode::CALL_KEEPS_ARGS;
        }
        let rare = RareFuncMeta {
            this_slot: if state.is_derived_ctor { state.this_slot } else { None },
            template_sites: state.template_sites.into_boxed_slice(),
            eval_sites: state.eval_sites.into_boxed_slice(),
            dynamic_vars: state.dynamic_vars.into_boxed_slice(),
            eval_pcs,
            mapped_params: mapped_params.into_boxed_slice(),
            strict_ranges,
            eval_var_env_upvalue,
        };
        let callee_src = source.filter(|_| state.has_callee_source && !callees.is_empty()).map(|s| s.text);
        let em = std::mem::take(&mut state.em);
        let mut consts = em.consts;
        consts.extend_from_slice(&encoded.const_regs);
        let mut discarded_calls = Vec::new();
        for index in em.discarded_calls {
            let at = pc(index) as usize;
            discarded_calls.resize(at / 64 + 1, 0u64);
            discarded_calls[at / 64] |= 1 << (at % 64);
        }
        let cold = ColdFuncMeta {
            source,
            line_table,
            callee_spans: callees,
            execution: crate::bytecode::ExecutionMeta::for_body(&encoded.ops, discarded_calls),
            callee_src,
            callee_pool: state.callee_pool.into_boxed_str(),
            module_id: self.module_id,
            handlers: encoded.handlers,
            cold_atoms: em.cold_atoms.into_boxed_slice(),
            regexps: em.regexps.into_boxed_slice(),
            global_decls: em.global_decls.into_iter().map(Vec::into_boxed_slice).collect(),
            rare: None,
            lazy: None,
            leaf: None,
        };
        let mut code = FunctionBytecode {
            ops: encoded.ops,
            ic_atoms: state.ic_atoms.into_boxed_slice(),
            gc_atoms,
            consts: consts.into_boxed_slice(),
            upvalue_descs: upvalue_descs.into_boxed_slice(),
            children: state.children.into_boxed_slice(),
            cold: cold.boxed(rare),
            name,
            name_str,
            source_name: self.source_name,
            formal_length: params
                .iter()
                .take_while(|p| !matches!(p, Pattern::Default(..) | Pattern::Rest(_)))
                .count() as u16,
            param_count,
            frame_size: encoded.frame_size,
            const_base: local_count,
            const_regs: encoded.const_regs.len() as u8,
            kind: node.kind,
            flags,
            call,
        };
        if cfg!(debug_assertions) {
            if let Err(e) = crate::reg_bytecode::verify_reg_bytecode(&code.reg_code()) {
                let listing = crate::reg_bytecode::disassemble_reg(&code.reg_code());
                panic!("compiled bytecode fails verification at line {}: {e:?}\n{listing}", node.line);
            }
        }
        code.note_entry();
        if !dynamic && state.lazy_arguments.is_none() && self.private_captures(&code) {
            code.call |= crate::bytecode::CALL_PRIVATE_CAPTURES;
        }
        Ok(code)
    }

    /// A snapshot can replace a local cell only if its closure is the
    /// last and sole user. Forward branches may skip a capture, so the
    /// union of all preceding captures is conservative at joins.
    fn private_captures(&self, code: &FunctionBytecode) -> bool {
        use crate::reg_bytecode::{register_effects, sites, Opcode, MAX_TRACKED_REGS};
        if code.children.is_empty() || code.frame_size as usize > MAX_TRACKED_REGS
            || !matches!(code.kind, FuncKind::Normal | FuncKind::Arrow | FuncKind::Method)
            || code.is_async() || code.is_generator() || code.uses_arguments() || !code.handlers().is_empty()
        {
            return false;
        }
        let mut captured = 0u64;
        for site in sites(&code.ops) {
            let insn = site.insn;
            if site.target().is_some_and(|target| target <= site.pc)
                || matches!(insn.op, Opcode::BuildArguments | Opcode::ForInNext)
            {
                return false;
            }
            let Some((reads, writes)) = register_effects(&insn) else { return false };
            if insn.op == Opcode::MakeClosure {
                let child = self.heap.func(code.children[insn.b as usize]);
                for desc in child.upvalue_descs.iter().filter(|d| d.is_local) {
                    let bit = 1u64 << desc.index;
                    if captured & bit != 0 { return false; }
                    captured |= bit;
                }
            }
            if (reads | writes) & captured != 0 { return false; }
        }
        captured != 0
    }

    /// Annex B.3.3: evaluating a hoisted block function declaration copies
    /// the block's binding to the function-scoped `var` of the same name.
    pub(super) fn annex_b_store(&mut self, name: Atom) -> CResult<()> {
        self.load_ident(name)?;
        let depth = self.f().body_scope_depth;
        let hidden = self.chain.hide_from(depth);
        let strict = self.f().strict;
        let r = if self.is_script() {
            let mode = self.mode;
            match mode {
                // A script-level copy is skipped at run time when a global lexical
                // binding took the name (B.3.3.2).
                CompileMode::Script if self.resolve(name)? == Resolved::Global => {
                    self.emit(VOp::StoreAnnexBGlobal(name));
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
                        match self.resolve_static(name)? {
                            Resolved::Upvalue { index, .. } => {
                                self.emit(VOp::SetUpvalue(index));
                                Ok(())
                            }
                            Resolved::Local { slot, .. } => {
                                self.emit(VOp::SetLocal(slot));
                                Ok(())
                            }
                            _ => self.store_ident(name),
                        }
                    } else if site.has_own_eval_env {
                        self.emit(VOp::StoreAnnexBEvalVar(name));
                        Ok(())
                    } else {
                        self.emit(VOp::SetGlobal(name));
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
        self.emit(VOp::Pop);
        Ok(())
    }
}
