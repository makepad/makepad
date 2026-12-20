//! What native code accepts of a function, and the register dataflow it is
//! lowered from. `verify_reg_bytecode` proves every operand in bounds once;
//! nothing below or in the generated code tests them again.
use makepad_js::bytecode::{FuncKind, FunctionBytecode};
use makepad_js::jit::jit_ic_rows;
use makepad_js::reg_bytecode::{sites, verify_reg_bytecode, ExceptionHandler, Insn, Opcode, RegOp};
pub(crate) use makepad_js::reg_bytecode::{
    register_effects as effects, register_span as span, RegSite as Site, MAX_TRACKED_REGS,
};
use makepad_js::{Atom, JsValue};
use std::hash::{DefaultHasher, Hash, Hasher};

/// The bytecode compiled code was made from, kept to recognize it again.
#[derive(PartialEq, Eq)]
pub(crate) struct Layout {
    pub ops: Box<[RegOp]>,
    /// The pcs native code starts at: the function's entry and loop headers.
    pub entries: Box<[bool]>,
    pub frame_size: usize,
    tables: makepad_js::reg_bytecode::TableLens,
    params: u16,
    kind: FuncKind,
    flags: u8,
    call: u8,
    atoms: Box<[Atom]>,
    /// The cache rows its instructions read: those of all its sites, or none.
    pub ic_rows: usize,
    /// An indexed property IC can use the same backing as GetElem or SetElem.
    pub index_keys: bool,
    consts: Box<[JsValue]>,
    const_base: u16,
    const_regs: u8,
    handlers: Box<[ExceptionHandler]>,
    /// Whether the frame can leave captured registers behind.
    captures: bool,
    /// A profiled baseline must recheck this mask on every image import.
    pub captured_locals: Option<u64>,
}

/// The dataflow of one compilation.
pub(crate) struct Flow {
    /// The instructions native code reaches from its entries, in order. A
    /// handler runs in the interpreter until a loop in it enters here.
    pub sites: Vec<Site>,
    /// By pc, the registers whose values the function, a handler or a closure
    /// can still read there. Empty for a frame with untracked registers.
    live: Vec<u64>,
    /// Locals a closure or mapped `arguments` can read and write.
    pub captured: u64,
    /// Immutable local aliases of an unobserved arguments object, including its binding.
    pub arguments: u64,
}

impl Flow {
    /// None when nothing is known about the registers at `pc`.
    pub fn live(&self, pc: usize) -> Option<u64> {
        self.live.get(pc).copied()
    }

    pub fn loops(&self) -> bool {
        self.sites.iter().any(|site| site.target().is_some_and(|to| to <= site.pc))
    }

    pub fn reads_arguments(&self, insn: Insn) -> bool {
        self.arguments != 0 && matches!(insn.op, Opcode::GetElem | Opcode::GetPropIC)
            && self.arguments >> insn.b & 1 != 0
    }
}

/// The registers of a tracked frame that an accepted instruction writes.
pub(crate) fn writes(insn: &Insn) -> u64 {
    effects(insn).expect("accepted instruction").1
}

pub(crate) fn is_back_edge(op: Opcode) -> bool {
    matches!(op, Opcode::JmpBack | Opcode::IncJmpBackLt | Opcode::IncJmpBackLe | Opcode::DecJmpBackGe0)
}

pub(crate) fn eligible(code: &FunctionBytecode) -> bool {
    !code.ops.is_empty()
        && code.ops.len() <= 4096
        && code.frame_size <= 1024
        && !code.is_generator()
        && !code.is_async()
        && code.kind != FuncKind::DerivedConstructor
        && code.eval_sites().is_empty()
        && code.dynamic_vars().is_empty()
        && code.strict_ranges().is_empty()
}

/// Whether anything but the frame's own instructions can reach its locals.
fn captures(code: &FunctionBytecode) -> bool {
    !code.children.is_empty() || !code.mapped_params().is_empty()
}

/// Only these constants and property keys affect instruction selection. The
/// rest are operands in the current function's tables, including on reload.
pub(crate) fn immediate(k: JsValue) -> bool {
    k.is_number() || k.is_bool() || k.is_nullish()
}

fn literal(k: JsValue) -> JsValue {
    if immediate(k) { k } else { JsValue::HOLE }
}

fn property_key(atom: Atom) -> Atom {
    if matches!(atom, Atom::CALL | Atom::LENGTH | Atom::EXEC) || atom.as_index().is_some() { atom } else { Atom::EMPTY }
}

/// The hash selects a candidate only. Layout::matches must still compare
/// every input to lowering and to the operand verifier before reuse.
pub(crate) fn fingerprint(code: &FunctionBytecode) -> u64 {
    let mut h = DefaultHasher::new();
    code.ops.hash(&mut h);
    (code.frame_size, code.param_count, code.flags, code.call, code.kind as u8,
        code.const_base, code.const_regs, captures(code)).hash(&mut h);
    for &k in &code.consts { literal(k).hash(&mut h); }
    for &key in &code.ic_atoms { property_key(key).hash(&mut h); }
    for eh in code.handlers() {
        (eh.start_pc, eh.end_pc, eh.handler_pc, eh.val_reg, eh.kind_reg).hash(&mut h);
    }
    h.finish()
}

impl Layout {
    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.ops)
            + std::mem::size_of_val(&*self.entries)
            + std::mem::size_of_val(&*self.atoms)
            + std::mem::size_of_val(&*self.consts)
            + std::mem::size_of_val(&*self.handlers)
    }

    pub fn matches(&self, code: &FunctionBytecode) -> bool {
        eligible(code)
            && self.frame_size == usize::from(code.frame_size)
            && (self.const_base, self.const_regs) == (code.const_base, code.const_regs)
            && self.tables == code.reg_code().tables
            && (self.params, self.kind, self.flags, self.call) == (code.param_count, code.kind, code.flags, code.call)
            && self.atoms.iter().copied().eq(code.ic_atoms.iter().copied().map(property_key))
            && self.captures == captures(code)
            && self.ops == code.ops
            && self.consts.iter().copied().eq(code.consts.iter().copied().map(literal))
            && *self.handlers == *code.handlers()
    }

    pub fn verify(code: &FunctionBytecode) -> Option<(Self, Flow)> {
        Self::analyze(code, None)
    }

    pub fn captures(&self) -> bool {
        self.captured_locals.map_or(self.captures, |mask| mask != 0)
    }

    /// Check the current children before looking up a specialized image.
    /// A matching parent layout can have different child captures in the
    /// next VM. Lazy compilation preserves the stub's upvalue descriptors.
    pub fn specialize(code: &FunctionBytecode, vm: &makepad_js::vm::Vm) -> Option<(Self, Flow)> {
        if !code.mapped_params().is_empty() || code.children.iter().any(|&child| {
            vm.heap.func(child).upvalue_descs.iter().any(|d| d.is_local)
        }) { return None; }
        Self::analyze(code, Some(0))
    }

    pub fn analyze(code: &FunctionBytecode, captured_locals: Option<u64>) -> Option<(Self, Flow)> {
        if !eligible(code) || verify_reg_bytecode(&code.reg_code()).is_err() {
            return None;
        }
        let mut all = Vec::new();
        let mut entries = vec![false; code.ops.len()];
        entries[0] = true;
        for site in sites(&code.ops) {
            effects(&site.insn)?;
            if is_back_edge(site.insn.op) {
                entries[site.target()?] = true;
            }
            all.push(site);
        }
        let flow = Flow::new(code, all, &entries, captured_locals);
        Some((
            Self {
                ops: code.ops.clone(),
                entries: entries.into(),
                frame_size: usize::from(code.frame_size),
                tables: code.reg_code().tables,
                params: code.param_count,
                kind: code.kind,
                flags: code.flags,
                call: code.call,
                atoms: code.ic_atoms.iter().copied().map(property_key).collect(),
                ic_rows: jit_ic_rows(code),
                index_keys: code.ic_atoms.iter().any(|atom| atom.as_index().is_some()),
                consts: code.consts.iter().copied().map(literal).collect(),
                const_base: code.const_base,
                const_regs: code.const_regs,
                handlers: code.handlers().into(),
                captures: captures(code),
                captured_locals,
            },
            flow,
        ))
    }
}

impl Flow {
    fn new(code: &FunctionBytecode, all: Vec<Site>, entries: &[bool], captured_locals: Option<u64>) -> Self {
        let tracked = usize::from(code.frame_size) <= MAX_TRACKED_REGS;
        let captured = if tracked && captures(code) {
            captured_locals.unwrap_or_else(|| span(0, code.const_base.into()))
        } else { 0 };
        let arguments = code.argument_aliases().unwrap_or(0);
        let live = if tracked { liveness(code, &all, captured) } else { Vec::new() };

        let mut reached = entries.to_vec();
        let mut work: Vec<usize> = (0..entries.len()).filter(|&pc| entries[pc]).collect();
        while let Some(pc) = work.pop() {
            let Some(site) = Site::at(&code.ops, pc) else { continue };
            for to in site.successors() {
                if !std::mem::replace(&mut reached[to], true) {
                    work.push(to);
                }
            }
        }
        let mut sites = all;
        sites.retain(|site| reached[site.pc]);
        Self { sites, live, captured, arguments }
    }
}

/// Backward liveness to a fixed point. An instruction in a protected region
/// can leave for its handler with the registers it found, so what the handler
/// reads stays live across the whole region.
fn liveness(code: &FunctionBytecode, sites: &[Site], captured: u64) -> Vec<u64> {
    let constant = span(code.const_base.into(), code.const_regs.into());
    let mut live = vec![0; code.ops.len()];
    loop {
        let mut changed = false;
        for site in sites.iter().rev() {
            let (reads, writes) = effects(&site.insn).expect("accepted instruction");
            let after = site.successors().fold(0, |regs, to| regs | live[to]);
            let mut regs = captured | reads | after & !writes;
            for h in code.handlers().iter().filter(|h| h.covers(site.pc as u32)) {
                // The unwinder writes these two. `NO_REG` is past every tracked one.
                let written = [h.val_reg, h.kind_reg].into_iter().filter(|&r| usize::from(r) < MAX_TRACKED_REGS);
                regs |= live[h.handler_pc as usize] & !written.fold(0, |regs, r| regs | span(r.into(), 1));
            }
            regs &= !constant;
            changed |= std::mem::replace(&mut live[site.pc], regs) != regs;
        }
        if !changed {
            return live;
        }
    }
}

#[cfg(test)]
mod tests {
    use makepad_js::reg_bytecode::insns;
    use super::*;
    use makepad_js::JsRuntime;

    /// Analyses the function `f` of `source`.
    fn with_function(source: &str, check: impl FnOnce(&FunctionBytecode, Option<(Layout, Flow)>)) {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(source, "flow.js").unwrap();
        let f = rt.get_global("f").as_obj().unwrap();
        rt.with_context(None, |cx| {
            let code = cx.vm.heap.func(cx.vm.closure_func(f).unwrap()).clone();
            check(&code, Layout::verify(&code));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn array_literals_can_read_the_entire_tracked_frame() {
        for first in [0, 1] {
            let insn = Insn { op: Opcode::NewArray, a: first, b: first, c: MAX_TRACKED_REGS as u32 - first };
            let (reads, writes) = effects(&insn).unwrap();
            assert_eq!(reads, u64::MAX << first);
            assert_eq!(writes, 1 << first);
        }
    }

    #[test]
    fn argument_reads_allow_immutable_aliases_only() {
        with_function(r#"
            function f() {
                var result = null, values = arguments;
                for (var i = values.length - 1; i >= 0; --i) result = new Node(values[i], result);
                return result;
            }
        "#, |_, flow| {
            let (_, flow) = flow.unwrap();
            let reads = flow.sites.iter().filter(|s| flow.reads_arguments(s.insn));
            assert_eq!(reads.map(|s| s.insn.op).collect::<Vec<_>>(), [Opcode::GetPropIC, Opcode::GetElem]);
        });
        for source in [
            "function f(x) { x++; return arguments[0]; }",
            "function f() { var a = arguments; a[1] = 4; return arguments[1]; }",
            "function f() { return arguments[arguments]; }",
            "function f() { var a = arguments; return a; }",
            "function f() { return () => arguments[0]; }",
            "function f() { var a = arguments; if (a.length) a = {}; return a[0]; }",
        ] {
            with_function(source, |_, flow| assert_eq!(flow.unwrap().1.arguments, 0, "{source}"));
        }
    }

    #[test]
    fn registers_stay_live_for_handlers_and_closures() {
        with_function("function f(a, b, g) { let x = a; try { x = b; g(); x = 0; g(); } catch (e) { return x; } return 1; }", |code, flow| {
            let (_, flow) = flow.unwrap();
            let h = code.handlers().last().unwrap();
            let read = flow.live(h.handler_pc as usize).unwrap();
            assert_ne!(read & !span(h.val_reg.into(), 1), 0, "the handler reads `x`");
            let calls = insns(&code.ops).filter(|(pc, i)| i.op == Opcode::Call && h.covers(*pc as u32));
            for (pc, _) in calls {
                assert_eq!(flow.live(pc).unwrap() & read & !span(h.val_reg.into(), 1), read & !span(h.val_reg.into(), 1));
            }
            assert!(flow.sites.iter().all(|s| s.pc != h.handler_pc as usize), "only a loop enters native code in a handler");
        });
        with_function("function f(a, g) { let x = a; g(() => x); x = 2; return g(1); }", |code, flow| {
            let (layout, flow) = flow.unwrap();
            assert_eq!(flow.captured, span(0, code.const_base.into()));
            assert!(flow.sites.iter().all(|s| flow.live(s.pc).unwrap() & flow.captured == flow.captured));
            assert!(layout.matches(code));
        });
        with_function("function f(o) { let n = 1000; for (let i = 0; i < n; i++) o.g(i); }", |code, flow| {
            let loads_n = insns(&code.ops).any(|(_, i)| i.op == Opcode::LoadI16 && i.b as usize >= MAX_TRACKED_REGS);
            assert!(loads_n, "an operand that is no register");
            assert_eq!(flow.unwrap().1.live(0), Some(span(0, 1)), "only `o` is read before it is written");
        });
    }

    #[test]
    fn loops_enter_at_their_headers_and_rare_code_is_declined() {
        with_function("function f(n, g) { let s = 0; for (let i = 0; i < n; i++) { s += i; while (g(i)) s++; } return s; }", |code, flow| {
            let (layout, flow) = flow.unwrap();
            let headers = flow.sites.iter().filter(|s| is_back_edge(s.insn.op)).map(|s| s.target().unwrap());
            assert!(headers.clone().count() >= 2);
            assert!(headers.clone().all(|pc| layout.entries[pc]));
            assert!(layout.entries[0] && layout.entries.iter().filter(|e| **e).count() >= 3);
            assert_eq!(flow.sites.len() + 1, insns(&code.ops).count(), "all but the return after `return s`");
        });
        with_function("function f(g, a) { return g(...a); }", |_, flow| {
            let (_, flow) = flow.expect("ordinary spread call");
            let call = flow.sites.iter().find(|s| s.insn.op == Opcode::CallSpread).unwrap();
            let window = span(call.insn.b, 3);
            assert_eq!(effects(&call.insn), Some((window, span(call.insn.a, 1))));
            assert_eq!(flow.live(call.pc).unwrap() & window, window);
        });
        for source in [
            "function* f() { yield 1; }",
            "async function f() { await 1; }",
            "function f(a) { return eval(a); }",
            "function f(a) { with (a) { return b; } }",
            "function f(g, a) { 'use strict'; return g(...a); }",
            "function f() { return class { #x = 1; }; }",
        ] {
            with_function(source, |_, flow| assert!(flow.is_none(), "{source}"));
        }
    }
}
