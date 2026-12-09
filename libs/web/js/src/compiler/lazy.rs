//! Stubs and deferred compiles (`crate::lazy`).
//!
//! At the end of every function's compile, `finish_function` decides whether
//! an inner function stays compiled or becomes a stub. The deferred compile
//! of a stub (`compile_lazy`) compiles only its own body: each child it meets
//! is replayed (`replay_kid`), not compiled.

use super::*;
use crate::lazy::{LazyBody, LazyKid, Seed, LC_ALLOW_SUPER_CALL, LC_CLASS_INITIALIZER, LC_IN_FUNCTION, LC_SELF_BINDING};

/// What a deferred compile of a function needs about one child.
pub(super) struct KidInfo {
    /// The child's upvalue names, `None` when one is not a plain name.
    seed: Option<Seed>,
    span_start: u32,
}

/// The stub a deferred compile compiles.
pub(super) struct LazyRoot<'a> {
    pub(super) stub: &'a FunctionBytecode,
    pub(super) body: &'a LazyBody,
    next_kid: usize,
}

impl LazyRoot<'_> {
    /// `(in_function, allow_super_call, class_initializer)` of the stub, as
    /// its first compile found them in its enclosing function.
    pub(super) fn context(&self) -> (bool, bool, bool) {
        let has = |bit: u8| self.body.flags & bit != 0;
        (has(LC_IN_FUNCTION), has(LC_ALLOW_SUPER_CALL), has(LC_CLASS_INITIALIZER))
    }
}

/// What `function` hands `finish_function` besides the bytecode.
pub(super) struct Finished {
    pub(super) seed: Option<Vec<(Atom, BindingKind)>>,
    pub(super) kids: Vec<KidInfo>,
    /// Names in it or around it may bind dynamically.
    pub(super) dynamic: bool,
    /// `LC_*` bits.
    pub(super) ctx: u8,
}

/// A stub must save at least this many bytes over the compiled function.
const MIN_STUB_SAVING: usize = 64;
/// A function with more direct children stays compiled: it is a bundle's
/// wrapper (an IIFE or a module callback) that runs once at load, and as a
/// stub it would keep a `LazyKid` per child and parse every child again on
/// that call. Its children still become stubs.
const MAX_STUB_KIDS: usize = 256;

impl Compiler<'_> {
    fn span_start(&self, id: FuncNodeId) -> u32 {
        match self.ast.func_source(id) {
            Some(FnSource::Span { start, .. }) => start,
            _ => u32::MAX,
        }
    }

    /// Allocates the function just compiled: as a stub when it qualifies,
    /// else as it is. The deferred compile's own root is handed back in
    /// `lazy_out` instead.
    pub(super) fn finish_function(&mut self, id: FuncNodeId, code: FunctionBytecode, done: Finished) -> CResult<FuncId> {
        if self.fns.is_empty() {
            if self.lazy_root.is_some() {
                self.lazy_out = Some(code);
                return Ok(FuncId(u32::MAX));
            }
            return Ok(self.heap.alloc_func(code));
        }
        let Finished { seed, kids, dynamic, ctx } = done;
        let seed: Option<Seed> = seed.map(Seed::from);
        let span_start = self.span_start(id);
        let parent = self.f();
        parent.dynamic |= dynamic;
        parent.kids.push(KidInfo { seed: seed.clone(), span_start });
        let parse = self.ast.lazy_parse(id);
        let qualifies = self.strip
            && !dynamic
            && span_start != u32::MAX
            && matches!(code.kind, FuncKind::Normal | FuncKind::Arrow | FuncKind::Method)
            && !self.ast.func(id).class_initializer
            && code.this_slot().is_none()
            && code.children.len() == kids.len()
            && kids.len() <= MAX_STUB_KIDS
            && kids.iter().all(|k| k.seed.is_some());
        let (Some(parse), Some(seed), true) = (parse, seed, qualifies) else {
            return Ok(self.heap.alloc_func(code));
        };
        let kids: Box<[LazyKid]> = kids
            .into_iter()
            .map(|k| LazyKid { seed: k.seed.expect("checked"), span_start: k.span_start })
            .collect();
        let stub = stub_of(&code, LazyBody { parse, seed, kids, flags: ctx });
        let code_bytes = crate::gc_sweep::func_bytes(&code)
            + crate::gc::regex_constants(&code).map(|re| re.approx_bytes()).sum::<usize>();
        if crate::gc_sweep::func_bytes(&stub) + MIN_STUB_SAVING > code_bytes {
            return Ok(self.heap.alloc_func(code));
        }
        Ok(self.heap.alloc_func(stub))
    }

    /// A child of the stub being compiled: replays its captures against the
    /// stub's scopes, as compiling it did, and returns the id it has.
    pub(super) fn replay_kid(&mut self, id: FuncNodeId) -> CResult<FuncId> {
        let span_start = self.span_start(id);
        let root = self.lazy_root.as_mut().expect("deferred compile");
        let k = root.next_kid;
        root.next_kid += 1;
        let (Some(&func), Some(kid)) = (root.stub.children.get(k), root.body.kids.get(k)) else {
            return self.err("Deferred compile met more functions than its first compile");
        };
        if kid.span_start != span_start {
            return self.err("Deferred compile met its functions in another order");
        }
        let seed = kid.seed.clone();
        self.chain.push_func();
        let resolved = seed.iter().all(|&(name, kind)| self.chain.replay_capture(name).is_some_and(|(_, k)| k == kind));
        let (_, descs) = self.chain.pop_func();
        if !resolved || *descs != *self.heap.func(func).upvalue_descs {
            return self.err("Deferred compile resolved a closure's captures differently");
        }
        Ok(func)
    }
}

/// The stub of `code`: what calls, `MakeClosure`, `toString`, `length`,
/// `name` and the collector read, and no code.
fn stub_of(code: &FunctionBytecode, body: LazyBody) -> FunctionBytecode {
    let gc_atoms = crate::lazy::stub_gc_atoms(code.name, &body.seed, &body.kids);
    let cold = ColdFuncMeta {
        source: code.source(),
        module_id: code.module_id(),
        lazy: Some(Box::new(body)),
        ..ColdFuncMeta::default()
    };
    FunctionBytecode {
        ops: Box::new([]),
        ic_atoms: Box::new([]),
        gc_atoms,
        consts: Box::new([]),
        upvalue_descs: code.upvalue_descs.clone(),
        children: code.children.clone(),
        cold: Some(Box::new(cold)),
        name: code.name,
        name_str: code.name_str,
        source_name: code.source_name,
        formal_length: code.formal_length,
        param_count: code.param_count,
        local_count: code.local_count,
        kind: code.kind,
        flags: code.flags,
    }
}

/// Compiles the body of `stub` from `ast`, the AST `parse_lazy` read again,
/// whose function `root` is the stub's.
pub(crate) fn compile_lazy(
    ast: &Ast,
    root: FuncNodeId,
    atoms: &AtomTable,
    heap: &mut GcHeap,
    stub: &FunctionBytecode,
    body: &LazyBody,
) -> CResult<FunctionBytecode> {
    let source = stub.source().expect("a stub has its source");
    let module_id = stub.module_id();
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
        strip: heap.lazy_functions,
        lazy_root: Some(LazyRoot { stub, body, next_kid: 0 }),
        lazy_out: None,
        heap,
    };
    let hint = (stub.name != Atom::EMPTY).then_some(stub.name);
    let line = ast.func(root).line;
    c.function(root, hint, body.flags & LC_SELF_BINDING != 0)?;
    let met_all = c.lazy_root.as_ref().is_some_and(|r| r.next_kid == stub.children.len());
    let code = c.lazy_out.take().filter(|_| met_all);
    let Some(code) = code.filter(|code| {
        code.upvalue_descs == stub.upvalue_descs
            && code.local_count == stub.local_count
            && code.param_count == stub.param_count
            && code.formal_length == stub.formal_length
            && code.flags == stub.flags
            && code.kind == stub.kind
            && code.name == stub.name
            && code.children == stub.children
    }) else {
        return Err(ParseError { message: "Deferred compile does not match the first compile".into(), line });
    };
    Ok(code)
}
