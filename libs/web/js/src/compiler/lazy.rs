//! Allocate a checked function's stub in its enclosing scope, then build
//! the body against exactly those captures when the stub is first called.

use super::*;
use crate::fast_hash::FastHashSet;
use crate::lazy::{LazyBody, PreFunc, LC_ALLOW_SUPER_CALL, LC_CLASS_INITIALIZER, LC_IN_FUNCTION, LC_SELF_BINDING};

pub(super) struct LazyRoot<'a> {
    pub(super) stub: &'a FunctionBytecode,
    pub(super) body: &'a LazyBody,
    /// Avoid quadratic lookups in large functions, and an allocation in small ones.
    free_index: Option<FastHashSet<Atom>>,
}

impl LazyRoot<'_> {
    pub(super) fn context(&self) -> (bool, bool, bool) {
        let has = |bit: u8| self.body.pre.ctx & bit != 0;
        (has(LC_IN_FUNCTION), has(LC_ALLOW_SUPER_CALL), has(LC_CLASS_INITIALIZER))
    }

    fn was_free(&self, name: Atom) -> bool {
        match &self.free_index {
            Some(index) => index.contains(&name),
            None => self.body.pre.free.contains(&name),
        }
    }
}

impl Compiler<'_> {
    /// An absent binding during a deferred compile is only a global if
    /// the pre-parse identified it as a free name in the first place.
    pub(super) fn check_global(&mut self, name: Atom) -> CResult<()> {
        if self.lazy_root.as_ref().is_some_and(|root| !root.was_free(name)) {
            return self.err(format!("Deferred compile missed capture '{}'", self.atoms.to_rc(name)));
        }
        Ok(())
    }

    /// Resolve free names in source order. The same operation marks the
    /// enclosing locals captured and threads upvalues through intermediate
    /// scopes for both retained code and stubs.
    pub(super) fn capture(&mut self, name: Atom) -> CResult<Option<BindingKind>> {
        match self.chain.replay_capture(name).map_err(|_| self.upvalue_error())? {
            Some((_, kind)) => Ok(Some(kind)),
            None => {
                self.check_global(name)?;
                Ok(None)
            }
        }
    }

    pub(super) fn stub(&mut self, id: FuncNodeId, name_hint: Option<Atom>, pre: &Rc<PreFunc>) -> CResult<FunctionBytecode> {
        if self.chain.has_dynamic_envs() {
            return self.err("Internal error: deferred function in a dynamic scope");
        }
        let Some(source) = self.fn_source(id) else {
            return self.err("Internal error: deferred function has no source");
        };
        self.chain.push_func();
        let mut seed = Vec::new();
        for &name in &pre.free {
            if let Some(kind) = self.capture(name)? {
                seed.push((name, kind));
            }
        }
        let (_, descs) = self.chain.pop_func();
        let name = pre.name.or(name_hint).unwrap_or(Atom::EMPTY);
        let cold = ColdFuncMeta {
            source: Some(source),
            module_id: self.module_id,
            lazy: Some(Box::new(LazyBody { pre: pre.clone(), seed: seed.into() })),
            ..ColdFuncMeta::default()
        };
        Ok(FunctionBytecode {
            ops: Box::new([]),
            ic_atoms: Box::new([]),
            gc_atoms: crate::lazy::stub_gc_atoms(name, pre),
            consts: Box::new([]),
            upvalue_descs: descs.into_boxed_slice(),
            children: Box::new([]),
            cold: Some(Box::new(cold)),
            name,
            name_str: self.heap.alloc_string(self.atoms.to_rc(name)),
            source_name: self.source_name,
            formal_length: pre.formal_length,
            param_count: pre.param_count,
            frame_size: 0,
            const_base: 0,
            const_regs: 0,
            kind: pre.kind,
            flags: pre.flags,
            call: 0,
        })
    }
}

/// Compile the body into a replacement for the existing heap entry.
/// Nested functions get their own entries here, in the live scope chain.
pub(crate) fn compile_lazy(
    ast: &Ast,
    root: FuncNodeId,
    atoms: &AtomTable,
    heap: &mut GcHeap,
    stub: &FunctionBytecode,
    body: &LazyBody,
) -> CResult<FunctionBytecode> {
    let source = stub.compilation_source().expect("a stub has its source");
    let module_id = stub.module_id();
    let free = &body.pre.free;
    let free_index = (free.len() > 16).then(|| free.iter().copied().collect());
    heap.parse_stats.peak_ast_nodes = heap.parse_stats.peak_ast_nodes.max(ast.peak_nodes());
    let mut c = Compiler {
        module_id,
        module_hoisted_fns: Vec::new(),
        ast,
        atoms,
        mode: CompileMode::Lazy(module_id),
        root_script: false,
        chain: ScopeChain::default(),
        fns: Vec::new(),
        source_name: stub.source_name,
        source_ids: vec![Some(source.text); ast.sources.len()],
        labels: Vec::new(),
        lazy_root: Some(LazyRoot { stub, body, free_index }),
        heap,
    };
    let hint = (stub.name != Atom::EMPTY).then_some(stub.name);
    let code = c.parsed_function(root, hint, body.pre.ctx & LC_SELF_BINDING != 0)?;
    // Only the compiled body says these, the last of them when it can do without the object.
    let settled = crate::bytecode::FN_MUTATES_PARAM | crate::bytecode::FN_LEAF | crate::bytecode::FN_USES_ARGUMENTS;
    if code.upvalue_descs != stub.upvalue_descs
        || code.param_count != stub.param_count
        || code.formal_length != stub.formal_length
        || (code.flags ^ stub.flags) & !settled != 0
        || code.kind != stub.kind
        || code.name != stub.name
    {
        return Err(ParseError { message: "Deferred compile does not match the stub".into(), line: ast.func(root).line });
    }
    Ok(code)
}
