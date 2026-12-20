//! The register interpreter's dispatch loop.
//!
//! A frame's registers are `vm.stack[base .. base + frame_size]`; while the
//! frame runs, the stack ends at its last register. A call's window
//! `[callee, this, args..]` sits in consecutive registers, and the callee's
//! frame starts right above `this`, so arguments become parameters in place.
//!
//! Active frame state (`fi`, `func_id`, `code`, `base`, `pc`, `fuel`) stays
//! in local variables so LLVM keeps them in registers across iterations.
//! Every throwing path, safepoint, callout, or cold opcode syncs `pc` and
//! `fuel` back to `Vm` via `sync_out!()` before transferring control and
//! reloads via `reload_frame!()` whenever frames or `pc` could have changed.
//! Opcodes below `HOT_OPCODES` run inline in their one-word form; their
//! `Wide` forms run one at a time through `run_dispatch::<true>`, and the
//! other opcodes in `exec_cold`.

use super::numeric::UnaryOp;
use super::ops::{TDZ_MESSAGE, THIS_MESSAGE};
use super::stack::Registers;
use super::*;
use crate::bytecode::{CALL_CONSTRUCTS, CALL_INLINE, CALL_KEEPS_ARGS, CALL_RAW_THIS, CALL_SAVES_ARGS};
use crate::builtins::typed_array::TypedArrayKind;
use crate::ic::{
    ic_define_prop_fast, ic_get_global_fast, ic_get_prop_cached, ic_get_prop_fast, ic_set_global_fast, ic_set_prop_cached,
    ic_set_prop_fast, GetHit, IcSite, SetHit,
};
use crate::jit::{JitCall, JitInvoke, JitTailCall, LeafResult, PropAccess};
use crate::reg_bytecode::{
    bit_imm, class_op, find_handler, hot_op as op, inc_dec, special, unary_misc, Insn, Opcode as O, RegOp, HOT_OPCODES, OP_WIDE,
};

// Keep the published opcode numbers stable for existing bytecode.
const GET_ITERATOR: u8 = O::GetIterator as u8;
const ITER_NEXT: u8 = O::IteratorNext as u8;
const CLASS_OP: u8 = O::ClassOp as u8;
const TAIL_CALL: u8 = O::TailCall as u8;
const FORWARD_CALL: u8 = O::ForwardCall as u8;
const BUILD_ARGUMENTS: u8 = O::BuildArguments as u8;
const IN: u8 = O::In as u8;
const COPY_DATA_PROPS: u8 = O::CopyDataProps as u8;
const FOR_IN_INIT: u8 = O::ForInInit as u8;
const FOR_IN_NEXT: u8 = O::ForInNext as u8;
const DELETE_ELEM: u8 = O::DeleteElem as u8;

// Decode narrow operands independently. A handler can take just the
// bytes it uses without materializing a temporary array.
macro_rules! narrow {
    ($word:expr, $tag:ident, $a:ident, $b:ident, $c:ident) => {
        let bits = $word.0;
        let $tag = bits as u8;
        let $a = (bits >> 8) as u8;
        let $b = (bits >> 16) as u8;
        let $c = (bits >> 24) as u8;
    };
}

/// How a cold instruction left the interpreter.
pub(super) enum Cold {
    /// Continue with the innermost frame at its published `pc`.
    Next,
    /// Suspension finished the frame at `entry` with this value.
    Done(JsValue),
    /// The running frame returns this value (a tail call that could not
    /// replace the frame).
    Return(JsValue),
}

enum NativeExit { Done(JsValue), Caller, Dispatch }

// The window stops before an operation that needs the outer dispatcher.
// Every completed instruction has committed its registers.
enum WindowExit {
    Boundary(usize, u64),
    BackEdge(usize, u64),
    Enter(u64),
    Return(JsValue, u64),
    Stepped,
}

impl JsContext<'_> {
    /// A native property site has guarded the receiver and prototype epoch.
    /// Read the live callback before invoking it, as it can replace itself.
    #[inline]
    pub fn jit_accessor(&mut self, slot: JsValue, receiver: JsValue, value: Option<JsValue>) -> Option<JsResult<JsValue>> {
        let pair = self.vm.heap.accessor(slot.as_accessor()?);
        let callee = if value.is_some() { pair.set? } else { pair.get? };
        Some(self.call_cached_accessor(callee, receiver, value.as_slice()))
    }

    pub(super) fn run_inner(&mut self, entry: usize) -> JsResult<JsValue> {
        self.run_dispatch::<false>(entry, 0)
    }

    /// The native slow path shares the interpreter's exact operand, call-site,
    /// exception and root semantics. Return and suspending opcodes stay in the
    /// outer dispatcher. The single-step specialization never enters native code.
    pub fn jit_step(&mut self, pc: u32) -> JsResult<()> {
        self.run_dispatch::<true>(self.vm.frames.len() - 1, pc).map(|_| ())
    }

    /// Executes a newly pushed callee frame synchronously from the native JIT helper
    /// path so the caller can resume native execution on return.
    pub fn jit_run_callee(&mut self, entry: usize) -> JsResult<JsValue> {
        self.run(entry)
    }

    /// Unwinds an exception thrown from a direct JIT callee invocation and resumes
    /// `entry` if a handler inside the callee frame caught it.
    pub fn jit_unwind_and_resume(&mut self, e: JsException, entry: usize) -> JsResult<JsValue> {
        match self.unwind(e, entry)? {
            Some(v) => Ok(v),
            None => self.run(entry),
        }
    }

    /// Pushes a normal non-constructor JS callee frame if it is already JIT-compiled
    /// so the JIT helper can call it directly without entering `run_dispatch`.
    pub fn jit_fast_inline_call(
        &mut self,
        caller_fi: usize,
        caller_next_pc: u32,
        argc: usize,
    ) -> Option<(usize, std::sync::Arc<dyn crate::jit::JsJitFunc>)> {
        self.jit_inline_call_with(caller_fi, caller_next_pc, argc, std::sync::Arc::clone)
    }

    /// The caller can already own this mapping. Inspect the currently installed
    /// code before taking another reference or committing the frame.
    #[inline]
    pub fn jit_inline_call_with<T>(
        &mut self,
        caller_fi: usize,
        caller_next_pc: u32,
        argc: usize,
        target: impl FnOnce(&std::sync::Arc<dyn crate::jit::JsJitFunc>) -> T,
    ) -> Option<(usize, T)> {
        match self.jit_direct_call_with(caller_fi, caller_next_pc, argc, false, target)? {
            JitCall::Frame(fi, compiled) => Some((fi, compiled)),
            JitCall::Returned => unreachable!(),
        }
    }

    /// The native caller can also accept a completed leaf in place of a frame.
    #[inline]
    pub fn jit_direct_call_with<T>(
        &mut self,
        caller_fi: usize,
        caller_next_pc: u32,
        argc: usize,
        allow_leaf: bool,
        target: impl FnOnce(&std::sync::Arc<dyn crate::jit::JsJitFunc>) -> T,
    ) -> Option<JitCall<T>> {
        let end = self.vm.stack.len();
        let call = self.jit_padded_call_with(caller_fi, caller_next_pc, end, argc, allow_leaf, target)?;
        if matches!(call, JitCall::Returned) {
            self.vm.stack.truncate(end - argc - 1);
        }
        Some(call)
    }

    /// Only the prefix through `end` is live. A completed leaf can reuse the
    /// caller's padding, as it cannot allocate or expose the stack to JS.
    /// A miss leaves the operands live for the caller to publish.
    #[inline]
    pub fn jit_padded_call_with<T>(
        &mut self,
        caller_fi: usize,
        caller_next_pc: u32,
        end: usize,
        argc: usize,
        allow_leaf: bool,
        target: impl FnOnce(&std::sync::Arc<dyn crate::jit::JsJitFunc>) -> T,
    ) -> Option<JitCall<T>> {
        let mode = if allow_leaf { JitInvoke::CallOrLeaf } else { JitInvoke::Call };
        self.jit_padded_invoke_with(caller_fi, caller_next_pc, end, argc, mode, target)
    }

    /// The caller has evaluated the callee and arguments into the window
    /// that ends at `end`. Only a direct `new` can construct here, with that
    /// same function as new.target.
    #[inline]
    pub fn jit_padded_invoke_with<T>(
        &mut self,
        caller_fi: usize,
        caller_next_pc: u32,
        end: usize,
        argc: usize,
        mode: JitInvoke,
        target: impl FnOnce(&std::sync::Arc<dyn crate::jit::JsJitFunc>) -> T,
    ) -> Option<JitCall<T>> {
        let vm = &mut *self.vm;
        if vm.frames.len() >= vm.budget.max_call_depth {
            return None;
        }
        let func_slot = end.checked_sub(argc.checked_add(2)?)?;
        let stack = vm.stack.get(..end)?;
        let oid = stack[func_slot].as_obj()?;
        let ObjectKind::Closure { func: callee_func, .. } = vm.heap.obj(oid).kind else {
            return None;
        };
        if matches!(mode, JitInvoke::Construct) {
            // An uninstalled callee still needs to warm up. Repeated helper
            // returns here would permanently bypass native-to-native calls.
            vm.jit_compiled_slot(callee_func)?;
            if let Some((value, entries)) = vm.construct_leaf(oid, callee_func, func_slot + 2, argc, vm.fuel) {
                vm.frames[caller_fi].pc = caller_next_pc;
                vm.fuel -= u64::from(entries);
                vm.stack[func_slot] = value;
                return Some(JitCall::Returned);
            }
        }
        let stack = &vm.stack[..end];
        let (installed, source, leaf) = vm.jit_compiled_slot(callee_func)?;
        let result = if matches!(mode, JitInvoke::CallOrLeaf) {
            leaf.and_then(|leaf| leaf.result(
                vm, callee_func, Some(source), oid, stack[func_slot + 1], &stack[func_slot + 2..],
            ))
        } else { None };
        if let Some(LeafResult::Returned { value, entries }) = result {
            vm.frames[caller_fi].pc = caller_next_pc;
            vm.fuel -= u64::from(entries);
            vm.stack[func_slot] = value;
            return Some(JitCall::Returned);
        }
        let compiled = target(installed);
        // A known non-leaf would otherwise pay for two extra property reads
        // on every call. Retire only the shortcut for this wrapper.
        if let Some(LeafResult::NonLeafTarget) = result {
            vm.heap.jit_meta[callee_func.0 as usize].leaf = None;
        }
        // Native targets were installed on an active frame. Their IC table
        // remains live with the function, even across collection.
        let ret_reg = (func_slot - vm.frames[caller_fi].base as usize) as u16;
        let entry = CallEntry::of(vm.heap.func(callee_func));
        let receiver = vm.stack[func_slot + 1];
        push_call_frame(
            vm, caller_fi, caller_next_pc as usize, ret_reg, entry, oid, callee_func, receiver, func_slot, argc,
            matches!(mode, JitInvoke::Construct),
        )?;
        Some(JitCall::Frame(caller_fi + 1, compiled))
    }

    /// Pops a normal non-constructor frame pushed by `jit_fast_inline_call` and leaves `result` on the stack.
    #[inline]
    pub fn jit_pop_fast_frame(&mut self, result: JsValue) {
        let end = self.jit_pop_padded_frame(result);
        self.vm.stack.truncate(end);
    }

    /// Finish a normal call while keeping the dead tail available to the
    /// native caller. Returns the live length for a return to the interpreter.
    #[inline]
    pub fn jit_pop_padded_frame(&mut self, result: JsValue) -> usize {
        let vm = &mut *self.vm;
        let frame = vm.frames.pop().expect("frame");
        debug_assert!(frame.kind == FrameKind::Normal);
        let slot = frame.base as usize - 2;
        let result = if frame.is_construct && !result.is_object() { vm.stack[slot + 1] } else { result };
        vm.leave_frame(&frame);
        vm.stack[slot] = result;
        slot + 1
    }

    /// Executes a `Call` or `Construct` whose window ends at the stack top
    /// without entering `run_dispatch`.
    #[inline]
    pub fn jit_call_step(&mut self, argc: usize, is_construct: bool) -> JsResult<()> {
        self.call_op(argc, is_construct).map(|_| ())
    }

    /// How `TailCall` of the window ending at the stack top in the innermost
    /// frame `fi` completes. Only a plain JS closure replaces a reusable
    /// frame; any other callee makes an ordinary call whose result the frame
    /// returns.
    pub fn jit_tail_call_kind(&self, fi: usize, argc: usize) -> JitTailCall {
        self.jit_padded_tail_call_kind(fi, self.vm.stack.len(), argc)
    }

    /// Classify before dropping the caller's padding. Only operands below
    /// `end` are live, and a non-replacing call may finish in this frame.
    #[inline]
    pub fn jit_padded_tail_call_kind(&self, fi: usize, end: usize, argc: usize) -> JitTailCall {
        let vm = &*self.vm;
        let frame = &vm.frames[fi];
        let reusable = vm.frames.len() == fi + 1 && frame.kind == FrameKind::Normal && !frame.is_construct;
        let callee = vm.stack[end - argc - 2];
        match callee.as_obj().map(|o| &vm.heap.obj(o).kind) {
            Some(ObjectKind::Closure { func, .. }) if reusable => {
                if matches!(vm.heap.func(*func).kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor) {
                    JitTailCall::Call
                } else {
                    JitTailCall::Replace
                }
            }
            Some(ObjectKind::BoundFn(_)) if reusable => JitTailCall::Interpreter,
            _ => JitTailCall::Call,
        }
    }

    /// Performs a `JitTailCall::Replace` transfer: the innermost frame becomes the
    /// callee's, at PC zero.
    pub fn jit_tail_call_step(&mut self, argc: usize) -> JsResult<()> {
        let done = self.tail_call_op(argc)?;
        debug_assert!(done.is_none(), "a replacing tail call returns no value");
        Ok(())
    }

    /// Defines a data field on a literal without executing script or collecting.
    pub fn jit_define_prop(&mut self, func: FuncId, ic: u16, obj: ObjId, val: JsValue) {
        if !ic_define_prop_fast(&mut self.vm.heap, func, ic, obj, val) {
            let atom = self.vm.heap.func(func).ic_atoms[ic as usize];
            self.ic_define_prop_miss(func, ic, atom, PropFlags::DEFAULT.0, obj, val);
        }
    }

    /// Runs `insn`, which makes a value or closes captured variables, in the innermost
    /// frame: no script runs, nothing is collected and it cannot fail. False for any other
    /// instruction.
    pub fn jit_make(&mut self, insn: Insn) -> bool {
        let Insn { op, a, b, c } = insn;
        let frame = self.vm.frames.last().expect("frame");
        let (func, base) = (frame.func, frame.base as usize);
        if matches!(op, O::NewArray | O::DefinePropIC | O::DefineComputedProp | O::BuildArguments | O::RestArgs) {
            self.vm.jit_load_const_regs();
        }
        let made = match op {
            O::BuildArguments => self.build_arguments(b != 0),
            O::RestArgs => self.vm.rest_args(b as usize),
            O::LoadKey => JsValue::private_key(self.vm.heap.func(func).cold_atom(b)),
            O::NewObject => JsValue::from_obj(self.vm.new_object()),
            O::NewRegExp => {
                let re = self.vm.heap.func(func).regexps()[b as usize].clone();
                JsValue::from_obj(self.vm.alloc_regexp(re))
            }
            O::NewArray => {
                let at = base + b as usize;
                JsValue::from_obj(self.vm.literal_from_regs(at, c as usize))
            }
            O::MakeClosure => {
                let child = self.vm.heap.func(func).children[b as usize];
                self.make_closure(child)
            }
            O::CloseUpval => {
                self.vm.close_upvalues(base + a as usize);
                return true;
            }
            O::DefineComputedProp => {
                self.vm.define_computed_prop(base + a as usize, base + b as usize, c != 0);
                return true;
            }
            O::DefinePropIC => {
                let (literal, val) = (self.vm.stack[base + a as usize], self.vm.stack[base + b as usize]);
                let (obj, ic) = (literal.as_obj().expect("literal object"), c as u16);
                // Storing gives the object another shape.
                self.vm.jit_refresh_ic(func, ic, PropAccess::Define, literal);
                self.jit_define_prop(func, ic, obj, val);
                return true;
            }
            _ => return false,
        };
        self.vm.stack[base + a as usize] = made;
        true
    }

    /// Resumes `e` at a handler of the innermost frame `fi`, if one covers
    /// its `pc`.
    pub fn jit_catch(&mut self, fi: usize, e: JsException) -> JsResult<()> {
        let covered = matches!(e, JsException::Thrown(_)) && self.vm.frames.len() == fi + 1 && {
            let frame = &self.vm.frames[fi];
            find_handler(self.vm.heap.func(frame.func).handlers(), frame.pc.saturating_sub(1), false).is_some()
        };
        if covered {
            self.unwind(e, fi)?;
            Ok(())
        } else {
            Err(e)
        }
    }

    /// `SINGLE` runs the instruction at `single_pc` alone, never in native code. It also
    /// reads `Wide` words, whose operands may name any register; the loop reaches all
    /// that its one-word instructions name through a fixed window.
    fn run_dispatch<const SINGLE: bool>(&mut self, entry: usize, single_pc: u32) -> JsResult<JsValue> {
        // The loop keeps these in registers: pass them to callees by value.
        // A reference that reaches a call LLVM does not inline keeps the
        // variable in memory for the whole loop.
        let mut fi = self.vm.frames.len() - 1;
        let mut func_id = self.vm.frames[fi].func;
        let mut code: Rc<FunctionBytecode> = Rc::clone(self.vm.heap.func(func_id));
        let mut base = self.vm.frames[fi].base;
        let mut pc = if SINGLE { single_pc } else { self.vm.frames[fi].pc } as usize;
        let mut fuel = self.vm.fuel;
        // A back-edge was taken, or (`SINGLE`) the instruction has run.
        let mut looped = false;
        // The frame's registers while instructions run. Whatever takes the whole VM ends this
        // borrow, and `registers!` starts the next.
        let mut vm: &mut Vm;
        let mut regs: Registers;
        self.vm.arm_pending_safepoint();

        macro_rules! registers {
            () => {
                vm = &mut *self.vm;
                regs = vm.stack.registers::<SINGLE>(base);
            };
        }

        macro_rules! sync_out {
            () => {
                self.vm.frames[fi].pc = pc as u32;
                self.vm.fuel = fuel;
            };
        }
        macro_rules! reload_frame {
            () => {{
                fi = self.vm.frames.len() - 1;
                let f = &self.vm.frames[fi];
                if f.func != func_id {
                    func_id = f.func;
                    code = Rc::clone(self.vm.heap.func(func_id));
                }
                base = f.base;
                pc = f.pc as usize;
                fuel = self.vm.fuel;
            }};
        }
        macro_rules! check_fuel {
            ($active:expr $(, $resume:ident!())?) => {{
                // The low bits are the countdown to the next cancellation poll.
                // Keeping them in the fuel word also makes callouts a single save/load.
                let fuel_until_safepoint = (fuel & SAFEPOINT_POLL_MASK) as u32;
                if fuel_until_safepoint <= $active.heap.safepoint_threshold.get() {
                    sync_out!();
                    self.handle_safepoint()?;
                    fuel = self.vm.fuel;
                    $($resume!();)?
                } else {
                    fuel -= 1;
                }
            }};
        }
        // A narrow register index is a byte (plus one for the receiver
        // of a method). Only a wide instruction can reach the far slice.
        macro_rules! reg {
            ($r:expr) => {
                if SINGLE { regs.get($r) } else { regs.near[1 + $r] }
            };
        }
        macro_rules! set_reg {
            ($r:expr, $v:expr) => {{
                let value = $v;
                if SINGLE { regs.set($r, value); } else { regs.near[1 + $r] = value; }
            }};
        }
        'frame: loop {
            if SINGLE {
                if looped {
                    sync_out!();
                    return Ok(JsValue::UNDEFINED);
                }
                looped = true;
            }

            // A frame that starts and a taken back-edge are the only places
            // native code is entered. On a side exit the interpreter starts at
            // the published pc exactly once.
            if !SINGLE && (looped || pc == 0) {
                if !looped {
                    // A frame's entry is a fuel safepoint; the back-edge has paid.
                    check_fuel!(self.vm);
                }
                looped = false;
                while self.vm.jit_backend().is_some() {
                    let old_fi = fi;
                    let old_func = func_id;
                    sync_out!();
                    match self.run_native_frame(fi, &code, pc, entry)? {
                        NativeExit::Done(value) => return Ok(value),
                        NativeExit::Caller => {
                            reload_frame!();
                            continue 'frame;
                        }
                        NativeExit::Dispatch => {
                            reload_frame!();
                            if pc != 0 || (fi == old_fi && func_id == old_func) { break; }
                        }
                    }
                }
            }

            let result = loop {
                let exit = self.run_window::<SINGLE>(entry, &mut code, base, pc, fuel)?;
                fi = self.vm.frames.len() - 1;
                let frame = &self.vm.frames[fi];
                func_id = frame.func;
                base = frame.base;
                match exit {
                    WindowExit::Boundary(at, left) => (pc, fuel) = (at, left),
                    WindowExit::Enter(left) => {
                        (pc, fuel) = (0, left);
                        continue 'frame;
                    }
                    WindowExit::BackEdge(at, left) => {
                        (pc, fuel) = (at, left);
                        looped = true;
                        continue 'frame;
                    }
                    WindowExit::Return(v, left) => {
                        fuel = left;
                        break v;
                    }
                    WindowExit::Stepped => return Ok(JsValue::UNDEFINED),
                }
                let ops: &[RegOp] = &code.ops;
                registers!();
                let w = ops[pc];
                narrow!(w, tag, ra, rb, rc);
                let wide = SINGLE && tag == OP_WIDE;
                const NARROW: Insn = Insn::sj(O::Jmp, 0);
                let (insn, words) = if wide { decoded(ops, pc) } else { (NARROW, 1) };
                let op = if wide { insn.op as u8 } else { tag };
                pc += words;
                // The operands; `bx`, and the signed `sbx` and `sj`, overlap `b`.
                macro_rules! a {
                    () => {
                        if wide { insn.a as usize } else { ra as usize }
                    };
                }
                macro_rules! b {
                    () => {
                        if wide { insn.b as usize } else { rb as usize }
                    };
                }
                macro_rules! c {
                    () => {
                        if wide { insn.c as usize } else { rc as usize }
                    };
                }
                macro_rules! bx {
                    () => {
                        if wide { insn.b as usize } else { (w.0 >> 16) as usize }
                    };
                }

                macro_rules! resume {
                    ($e:expr) => {{
                        sync_out!();
                        let value = $e?;
                        fuel = self.vm.fuel;
                        value
                    }};
                }
                macro_rules! call {
                    ($construct:expr, $forward:expr, $args:expr) => {{
                        let (dst, window, count) = $args;
                        let func_slot = base as usize + window;
                        let forward = $forward;
                        let argc = if forward {
                            vm.forward_arguments(fi, func_slot, base as usize + count)
                        } else { count };
                        // Only a forwarding call needs to prepare its arguments here.
                        let inline = if forward {
                            try_inline_js_call::<$construct>(vm, pc, dst as u16, func_slot, argc, fuel)
                        } else { None };
                        match inline {
                            Some(InlineCall::Frame(callee_func)) => {
                                fi += 1;
                                if callee_func != func_id {
                                    func_id = callee_func;
                                    code = Rc::clone(vm.heap.func(func_id));
                                }
                                base = func_slot as u32 + 2;
                                pc = 0;
                                continue 'frame;
                            }
                            Some(InlineCall::Throw(e)) => {
                                sync_out!();
                                return Err(e);
                            }
                            Some(InlineCall::Returned(value, entries)) => {
                                fuel -= u64::from(entries);
                                if forward { vm.stack.set_len(base as usize + code.frame_size as usize); }
                                registers!();
                                set_reg!(dst, value);
                            }
                            None => {
                                sync_out!();
                                self.vm.frames[fi].ret_reg = dst as u16;
                                let native = if $construct { None } else { self.call_native_window_interp(func_slot, argc) };
                                let v = if let Some(result) = native {
                                    if forward { self.vm.stack.set_len(base as usize + code.frame_size as usize); }
                                    result?
                                } else {
                                    self.vm.stack.truncate(func_slot + 2 + argc);
                                    if self.call_op(argc, $construct)? {
                                        reload_frame!();
                                        continue 'frame;
                                    }
                                    let vm = &mut *self.vm;
                                    vm.stack.set_len(base as usize + code.frame_size as usize);
                                    vm.stack[func_slot]
                                };
                                fuel = self.vm.fuel;
                                registers!();
                                set_reg!(dst, v);
                            }
                        }
                    }};
                }
                match op {
                    op::SET_UPVAL => {
                        let v = reg!(a!());
                        let id = vm.upvalue_id(bx!() as u16);
                        let old = match vm.heap.upvalue(id) {
                            Upvalue::Open(at) => std::mem::replace(&mut vm.stack[at], v),
                            Upvalue::Closed(old) => {
                                vm.heap.set_upvalue(id, Upvalue::Closed(v));
                                old
                            }
                        };
                        if old.is_hole() {
                            match vm.heap.upvalue(id) {
                                Upvalue::Open(at) => vm.stack[at] = old,
                                Upvalue::Closed(_) => vm.heap.set_upvalue(id, Upvalue::Closed(old)),
                            }
                            sync_out!();
                            return Err(self.vm.reference_error(TDZ_MESSAGE));
                        }
                    }
                    op::SET_GLOBAL_IC => {
                        let ic = bx!() as u16;
                        let v = reg!(a!());
                        resume!(self.ic_set_global_miss(func_id, ic, code.ic_atoms[ic as usize], v));
                    }
                    op::GET_GLOBAL_IC => {
                        let ic = bx!() as u16;
                        let v = resume!(self.ic_get_global_miss(func_id, ic, code.ic_atoms[ic as usize]));
                        registers!();
                        set_reg!(a!(), v);
                    }
                    op::GET_PROP_IC | op::GET_THIS_PROP_IC | op::GET_METHOD_IC | op::GET_THIS_METHOD_IC => {
                        let (obj, ic) = match op {
                            op::GET_THIS_PROP_IC | op::GET_THIS_METHOD_IC => (regs.this(), bx!() as u16),
                            _ => (reg!(b!()), c!() as u16),
                        };
                        let method = op == op::GET_METHOD_IC || op == op::GET_THIS_METHOD_IC;
                        let dest = (!SINGLE && !method).then_some(a!() as u16);
                        let Some(v) = resume!(self.get_prop_slow(func_id, ic, code.ic_atoms[ic as usize], obj, dest)) else {
                            reload_frame!();
                            continue 'frame;
                        };
                        registers!();
                        set_reg!(a!(), v);
                        if method {
                            set_reg!(a!() + 1, obj);
                        }
                    }
                    op::SET_PROP_IC | op::SET_THIS_PROP_IC => {
                        let (obj, ic, val) = if op == op::SET_THIS_PROP_IC {
                            (regs.this(), bx!() as u16, reg!(a!()))
                        } else {
                            (reg!(a!()), c!() as u16, reg!(b!()))
                        };
                        resume!(self.set_prop_slow(func_id, ic, code.ic_atoms[ic as usize], obj, val));
                    }
                    op::GET_ELEM => {
                        let (obj, key) = (reg!(b!()), reg!(c!()));
                        let v = resume!(self.get_elem(obj, key));
                        registers!();
                        set_reg!(a!(), v);
                    }
                    op::SET_ELEM => {
                        let (obj, key, val) = (reg!(a!()), reg!(b!()), reg!(c!()));
                        resume!(self.set_elem(obj, key, val));
                    }
                    op::CALL | FORWARD_CALL => call!(false, op == FORWARD_CALL, (a!(), b!(), c!())),
                    op::CONSTRUCT => call!(true, false, (a!(), b!(), c!())),
                    _ => {
                        let start = pc - words;
                        let (insn, words) = decoded(ops, start);
                        if !SINGLE && ((insn.op as u8) < HOT_OPCODES || insn.op == O::ForwardCall) {
                            // One of the instructions above, in its `Wide` form.
                            if insn.op == O::Ret {
                                break self.vm.stack[base as usize + insn.a as usize];
                            }
                            self.vm.fuel = fuel;
                            self.run_dispatch::<true>(fi, start as u32)?;
                            let called = self.vm.frames.len() - 1 != fi;
                            reload_frame!();
                            looped = !called && pc <= start;
                            continue 'frame;
                        }
                        pc = start + words;
                        sync_out!();
                        match self.exec_cold(insn, &code, fi, base as usize, entry)? {
                            Cold::Next => {
                                reload_frame!();
                                continue 'frame;
                            }
                            Cold::Done(v) => return Ok(v),
                            Cold::Return(v) => {
                                fuel = self.vm.fuel;
                                break v;
                            }
                        }
                    }
                }
                if SINGLE {
                    sync_out!();
                    return Ok(JsValue::UNDEFINED);
                }
            };
            let vm = &mut *self.vm;
            if fi != entry && vm.resume_caller(fi, &code, result) {
                fi -= 1;
                let frame = &vm.frames[fi];
                base = frame.base;
                pc = frame.pc as usize;
                if frame.func != func_id {
                    func_id = frame.func;
                    code = Rc::clone(vm.heap.func(func_id));
                }
            } else {
                vm.fuel = fuel;
                let frame = vm.frames.pop().expect("frame");
                vm.exit_scope(vm.current_realm, frame.args_start, frame.base);
                if let Some(done) = self.finish_return_slow(frame, result, &code, entry)? { return Ok(done); }
                reload_frame!();
            }
        }
    }

    #[inline(never)]
    fn run_native_frame(&mut self, fi: usize, code: &Rc<FunctionBytecode>, pc: usize, entry: usize) -> JsResult<NativeExit> {
        let id = self.vm.frames[fi].func;
        let Some(native) = self.vm.hot_function(id, code) else { return Ok(NativeExit::Dispatch) };
        let active_ptr = self.vm.heap.push_active_jit(&native);
        let call_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            native.call(self, fi, pc as u32)
        }));
        self.vm.heap.pop_active_jit(active_ptr);
        drop(native);
        let result = match call_res {
            Ok(r) => r?,
            Err(payload) => std::panic::resume_unwind(payload),
        };
        let Some(result) = result else { return Ok(NativeExit::Dispatch) };
        let frame = self.vm.frames.pop().expect("frame");
        self.vm.leave_frame(&frame);
        // Native tail calls replace the function.
        let code = Rc::clone(self.vm.heap.func(frame.func));
        Ok(match self.finish_return_slow(frame, result, &code, entry)? {
            Some(done) => NativeExit::Done(done),
            None => NativeExit::Caller,
        })
    }

    // Plain calls can switch register windows here. Native entry and
    // safepoints go through the dispatcher before the next instruction.
    #[inline(never)]
    fn run_window<const SINGLE: bool>(
        &mut self, entry: usize, owner: &mut Rc<FunctionBytecode>, mut base: u32, mut pc: usize, mut fuel: u64,
    ) -> JsResult<WindowExit> {
        let mut fi = self.vm.frames.len() - 1;
        let mut func_id = self.vm.frames[fi].func;
        let mut code: &FunctionBytecode = owner;
        let mut ops: &[RegOp] = &code.ops;
        // The current code stays pinned across callouts. Reuse its
        // reference for recursion, and release it on a frame switch.
        macro_rules! function {
            ($id:expr) => {
                if $id != func_id {
                    func_id = $id;
                    *owner = Rc::clone(self.vm.heap.func(func_id));
                    code = owner;
                    ops = &code.ops;
                }
            };
        }
        // The frame's registers while instructions run. Whatever takes the whole VM ends this
        // borrow, and `registers!` starts the next.
        let mut vm: &mut Vm;
        let mut regs: Registers;
        let mut captures: &[UpvalueId];
        let mut sites;

        macro_rules! registers {
            () => {
                vm = &mut *self.vm;
                regs = vm.stack.registers::<SINGLE>(base);
                captures = &[];
                sites = &vm.heap.ic_tables[func_id.0 as usize];
            };
        }

        macro_rules! sync_out {
            () => {
                self.vm.frames[fi].pc = pc as u32;
                self.vm.fuel = fuel;
            };
        }
        macro_rules! check_fuel {
            ($active:expr $(, $resume:ident!())?) => {{
                // The low bits are the countdown to the next cancellation poll.
                // Keeping them in the fuel word also makes callouts a single save/load.
                let fuel_until_safepoint = (fuel & SAFEPOINT_POLL_MASK) as u32;
                if SINGLE && fuel_until_safepoint <= $active.heap.safepoint_threshold.get() {
                    sync_out!();
                    self.handle_safepoint()?;
                    fuel = self.vm.fuel;
                    $($resume!();)?
                } else {
                    fuel -= 1;
                }
            }};
        }
        // A narrow register index is a byte (plus one for the receiver
        // of a method). Only a wide instruction can reach the far slice.
        macro_rules! reg {
            ($r:expr) => {
                if SINGLE { regs.get($r) } else { regs.near[1 + $r] }
            };
        }
        macro_rules! set_reg {
            ($r:expr, $v:expr) => {{
                let value = $v;
                if SINGLE { regs.set($r, value); } else { regs.near[1 + $r] = value; }
            }};
        }
        macro_rules! throw {
            ($e:expr) => {{
                if !SINGLE { return Ok(WindowExit::Boundary(pc - 1, fuel)); }
                sync_out!();
                return Err($e);
            }};
        }
        // A fallible slow path, run with the frame state published.
        macro_rules! slow {
            ($e:expr) => {{
                sync_out!();
                let v = $e?;
                fuel = self.vm.fuel;
                registers!();
                v
            }};
        }
        // A call that takes the VM and leaves the frame state as it is.
        macro_rules! whole {
            ($e:expr) => {{
                let v = $e;
                registers!();
                v
            }};
        }

        // A cached data read cannot call out. An accessor or a miss resumes
        // at the exact instruction, including the second read of a chain.
        macro_rules! member {
            ($obj:ident, $ic:expr, $at:expr) => {{
                let ic: u16 = $ic;
                match ic_get_prop_fast(&vm.heap, sites, ic, $obj, vm.proto_epoch) {
                    Some(v) => v,
                    None => {
                        let key = code.ic_atoms[ic as usize];
                        let hit = if let Some(id) = $obj.as_obj().filter(|_| !matches!(sites.get(ic as usize), Some(IcSite::Megamorphic))) {
                            vm.mega_cache.missing(&vm.heap, vm.heap.obj(id), key, vm.proto_epoch)
                                .or_else(|| index_key_get(&vm.heap, key, $obj)).map(GetHit::Value)
                        } else {
                            whole!(cached_prop(vm, func_id, ic, key, $obj))
                        };
                        let Some(GetHit::Value(v)) = hit else {
                            return Ok(WindowExit::Boundary($at, fuel));
                        };
                        v
                    }
                }
            }};
        }

        registers!();
        loop {
            // Slow instructions must enter before the first effect. In
            // particular, a fused counter can itself alias its bound.
            macro_rules! coerce {
                ($e:expr) => {{
                    if !SINGLE { return Ok(WindowExit::Boundary(pc - 1, fuel)); }
                    slow!($e)
                }};
            }
            let w = ops[pc];
            narrow!(w, tag, ra, rb, rc);
            let wide = SINGLE && tag == OP_WIDE;
            const NARROW: Insn = Insn::sj(O::Jmp, 0);
            let (insn, words) = if wide { decoded(ops, pc) } else { (NARROW, 1) };
            let op = if wide { insn.op as u8 } else { tag };
            pc += words;
            // The operands; `bx`, and the signed `sbx` and `sj`, overlap `b`.
            macro_rules! a {
                () => {
                    if wide { insn.a as usize } else { ra as usize }
                };
            }
            macro_rules! b {
                () => {
                    if wide { insn.b as usize } else { rb as usize }
                };
            }
            macro_rules! c {
                () => {
                    if wide { insn.c as usize } else { rc as usize }
                };
            }
            macro_rules! bx {
                () => {
                    if wide { insn.b as usize } else { (w.0 >> 16) as usize }
                };
            }
            macro_rules! sbx {
                () => {
                    if wide { insn.offset() } else { (w.0 as i32) >> 16 }
                };
            }
            macro_rules! sj {
                () => {
                    if wide { insn.offset() } else { (w.0 as i32) >> 8 }
                };
            }
            macro_rules! jump {
                ($off:expr) => {
                    pc = (pc as isize + ($off) as isize) as usize
                };
            }
            macro_rules! jump_back {
                ($off:expr) => {{
                    let end = pc;
                    jump!($off);
                    if !SINGLE && vm.jit_backend.is_some() {
                        if !vm.stay_in_window(func_id) { return Ok(WindowExit::BackEdge(pc, fuel)); }
                        registers!();
                    } else if !SINGLE && op != op::JMP_BACK && pc < end - 1 && matches!(ops[pc].0 as u8, op::GET_ELEM | op::INC_DEC | op::SET_ELEM) {
                        (pc, fuel) = super::dense::run(vm, code, base, pc, end, fuel);
                        registers!();
                    }
                }};
            }
            // Accumulation after a load, multiply or shift is common.
            // Integer overflow, signed zero and rounding follow the same
            // two distinct operations. Leave coercion at the add's pc.
            macro_rules! add_next {
                () => {
                    if !SINGLE {
                        narrow!(ops[pc], tag, dst, x, y);
                        if tag == op::ADD {
                            let (lhs, rhs) = (reg!(x as usize), reg!(y as usize));
                            if let Some(sum) = fast_arith(O::Add, lhs, rhs) {
                                set_reg!(dst as usize, sum);
                                pc += 1;
                            }
                        }
                    }
                };
            }
            // The object has only immutable local aliases. A key conversion
            // or a lookup on the prototype can expose and mutate it. Restore
            // every alias first and retry the original instruction once.
            macro_rules! argument {
                ($index:expr) => {{
                    let index = $index;
                    let value = whole!(index.and_then(|i| vm.frame_args(&vm.frames[fi]).get(i).copied()));
                    let Some(v) = value else {
                        self.materialize_arguments(code, fi);
                        pc -= words;
                        registers!();
                        continue;
                    };
                    v
                }};
            }
            macro_rules! invoke {
                ($construct:expr, $dst:expr, $window:expr, $argc:expr) => {{
                    let (dst, window, argc) = ($dst, $window, $argc);
                    let slot = base as usize + window;
                    match try_inline_js_call::<$construct>(vm, pc, dst as u16, slot, argc, fuel) {
                        Some(InlineCall::Throw(e)) => {
                            sync_out!();
                            return Err(e);
                        }
                        Some(InlineCall::Returned(v, entries)) => {
                            fuel -= u64::from(entries);
                            registers!();
                            set_reg!(dst, v);
                        }
                        Some(InlineCall::Frame(func)) => {
                            let ready = !SINGLE && (fuel & SAFEPOINT_POLL_MASK) > u64::from(vm.heap.safepoint_threshold.get())
                                && vm.stay_in_window(func);
                            function!(func);
                            if !ready { return Ok(WindowExit::Enter(fuel)); }
                            fi += 1;
                            base = slot as u32 + 2;
                            fuel -= 1;
                            pc = 0;
                            registers!();
                            continue;
                        }
                        None => return Ok(WindowExit::Boundary(pc - words, fuel)),
                    }
                }};
            }
            macro_rules! arithmetic {
                ($op:expr, $y:expr) => {{
                    let (x, y): (JsValue, JsValue) = (reg!(b!()), $y);
                    let r = match fast_arith($op, x, y) {
                        Some(r) => r,
                        None => coerce!(self.arith($op, x, y)),
                    };
                    set_reg!(a!(), r);
                }};
            }
            macro_rules! bitwise {
                ($op:expr, $y:expr) => {{
                    let (x, y): (JsValue, JsValue) = (reg!(b!()), $y);
                    let r = match int_operands(x, y) {
                        Some((x, y)) => int_bitwise($op, x, y),
                        None => coerce!(self.arith(bitwise_opcode($op), x, y)),
                    };
                    set_reg!(a!(), r);
                }};
            }
            macro_rules! compare {
                ($op:expr, $x:expr, $y:expr) => {{
                    let (x, y): (JsValue, JsValue) = ($x, $y);
                    match fast_cmp($op, x, y) {
                        Some(r) => r,
                        None => coerce!(self.compare($op, x, y)),
                    }
                }};
            }
            macro_rules! equal {
                ($x:expr, $y:expr) => {{
                    let (x, y): (JsValue, JsValue) = ($x, $y);
                    match JsValue::both_ints(x, y) {
                        Some((x, y)) => x == y,
                        None if y.is_nullish() => equals_null(&vm.heap, x),
                        None => match whole!(vm.loose_equals_plain(x, y)) {
                            Some(eq) => eq,
                            None => coerce!(self.equality(O::Eq, x, y)),
                        },
                    }
                }};
            }
            macro_rules! strict_equal {
                ($x:expr, $y:expr) => {{
                    let (x, y): (JsValue, JsValue) = ($x, $y);
                    match JsValue::strict_equals_plain(x, y) {
                        Some(eq) => eq,
                        None => whole!(vm.strict_equals(x, y)),
                    }
                }};
            }
            macro_rules! truthy {
                () => {{
                    let v = reg!(a!());
                    match v.as_bool() {
                        Some(b) => b,
                        None => !v.is_nullish() && whole!(vm.truthy(v)),
                    }
                }};
            }
            // Steps the counter of a fused loop in `a` by one.
            macro_rules! step {
                ($int:ident, $f64:tt, $unary:expr) => {{
                    let x = reg!(a!());
                    let next = match x.as_int().and_then(|i| i.$int(1)) {
                        Some(i) => JsValue::from_i32(i),
                        None => match x.as_number() {
                            Some(f) => JsValue::number(f $f64 1.0),
                            None => coerce!(self.unary($unary, x)),
                        },
                    };
                    set_reg!(a!(), next);
                    next
                }};
            }
            // Poll before a counter update. On a miss, the single
            // instruction path must still see the original counter.
            macro_rules! edge {
                () => {
                    if !SINGLE && (fuel & SAFEPOINT_POLL_MASK) as u32 <= vm.heap.safepoint_threshold.get() {
                        return Ok(WindowExit::Boundary(pc - 1, fuel));
                    }
                };
            }
            macro_rules! counted_up {
                ($cmp:expr) => {{
                    edge!();
                    if !SINGLE && !reg!(b!()).is_number() {
                        return Ok(WindowExit::Boundary(pc - 1, fuel));
                    }
                    let next = step!(checked_add, +, UnaryOp::Inc);
                    // `i`'s conversion may have changed the bound.
                    let pass = compare!($cmp, next, reg!(b!()));
                    // Every iteration is charged, the last one too.
                    check_fuel!(vm, registers!());
                    if pass {
                        jump_back!(-(c!() as isize));
                    }
                }};
            }
            match op {
                op::MOV => {
                    let v = reg!(b!());
                    set_reg!(a!(), v);
                    if !SINGLE {
                        while ops[pc].op_u8() == op::MOV {
                            let word = ops[pc];
                            set_reg!(word.a() as usize, reg!(word.b() as usize));
                            pc += 1;
                        }
                    }
                }
                op::LOAD_CONST => {
                    let v = code.consts[bx!()];
                    set_reg!(a!(), v);
                }
                op::LOAD_I16 => set_reg!(a!(), JsValue::from_i32(sbx!())),
                op::LOAD_SPECIAL => {
                    let v = match b!() as u8 {
                        special::UNDEFINED => JsValue::UNDEFINED,
                        special::NULL => JsValue::NULL,
                        special::TRUE => JsValue::TRUE,
                        special::FALSE => JsValue::FALSE,
                        special::HOLE => JsValue::HOLE,
                        special::THIS => {
                            let this = regs.this();
                            if this.is_hole() {
                                throw!(self.vm.reference_error(THIS_MESSAGE));
                            }
                            this
                        }
                        special::THIS_RAW => regs.this(),
                        special::NEW_TARGET => vm.frames[fi].new_target,
                        _ => JsValue::from_obj(vm.frames[fi].closure),
                    };
                    set_reg!(a!(), v);
                }
                op::CHECK_TDZ => {
                    if reg!(a!()).is_hole() {
                        throw!(self.vm.reference_error(TDZ_MESSAGE));
                    }
                }
                op::NEW_OBJECT => {
                    let o = vm.new_object();
                    registers!();
                    set_reg!(a!(), JsValue::from_obj(o));
                }
                op::NEW_ARRAY => {
                    let at = base as usize + b!();
                    let arr = vm.literal_from_regs(at, c!());
                    registers!();
                    set_reg!(a!(), JsValue::from_obj(arr));
                }
                op::DEFINE_PROP_IC => {
                    let (obj, val, ic) = (reg!(a!()).as_obj().expect("literal object"), reg!(b!()), c!() as u16);
                    if !ic_define_prop_fast(&mut vm.heap, func_id, ic, obj, val) {
                        self.ic_define_prop_miss(func_id, ic, code.ic_atoms[ic as usize], PropFlags::DEFAULT.0, obj, val);
                    }
                    registers!();
                }
                op::MAKE_CLOSURE => {
                    let v = whole!(self.make_closure(code.children[bx!()]));
                    set_reg!(a!(), v);
                }
                op::CLOSE_UPVAL => {
                    if !vm.open_upvalues.is_empty() {
                        vm.close_upvalues(base as usize + a!());
                        registers!();
                    }
                }
                op::GET_UPVAL => {
                    if captures.is_empty() {
                        captures = vm.heap.capture_cells(vm.frames[fi].closure);
                    }
                    let v = match vm.heap.upvalue(captures[bx!()]) {
                        Upvalue::Open(at) => {
                            let value = vm.stack[at];
                            regs = vm.stack.registers::<SINGLE>(base);
                            value
                        }
                        Upvalue::Closed(v) => v,
                    };
                    if v.is_hole() {
                        throw!(self.vm.reference_error(TDZ_MESSAGE));
                    }
                    set_reg!(a!(), v);
                    if !SINGLE {
                        narrow!(ops[pc], next, dst, window, argc);
                        if next == op::CALL {
                            pc += 1;
                            invoke!(false, dst as usize, window as usize, argc as usize);
                        } else if next == op::GET_ELEM && window as usize == a!() {
                            if let Some(item) = dense_elem(&vm.heap, v, reg!(argc as usize)) {
                                set_reg!(dst as usize, item);
                                pc += 1;
                            }
                        }
                    }
                }
                op::SET_GLOBAL_IC => {
                    let v = reg!(a!());
                    if !whole!(ic_set_global_fast(vm, func_id, bx!() as u16, v)) {
                        return Ok(WindowExit::Boundary(pc - words, fuel));
                    }
                }
                op::GET_GLOBAL_IC => {
                    let ic = bx!() as u16;
                    let v = match ic_get_global_fast(&vm.heap, &vm.global_lex, vm.global, vm.global_epoch, sites, ic) {
                        Some(v) => v,
                        None => return Ok(WindowExit::Boundary(pc - words, fuel)),
                    };
                    set_reg!(a!(), v);
                }
                BUILD_ARGUMENTS if code.deferred_arguments() != 0 => set_reg!(a!(), JsValue::HOLE),
                op::GET_PROP_IC | op::GET_THIS_PROP_IC | op::GET_METHOD_IC | op::GET_THIS_METHOD_IC => {
                    let this = matches!(op, op::GET_THIS_PROP_IC | op::GET_THIS_METHOD_IC);
                    let (obj, ic) = if this { (regs.this(), bx!() as u16) } else { (reg!(b!()), c!() as u16) };
                    let v = if obj.is_hole() && op == op::GET_PROP_IC && code.argument_register(b!()) {
                        let key = code.ic_atoms[ic as usize];
                        if key == Atom::LENGTH {
                            JsValue::from_u32(vm.frames[fi].args_len)
                        } else {
                            argument!(key.as_index().map(|i| i as usize))
                        }
                    } else {
                        member!(obj, ic, pc - words)
                    };
                    set_reg!(a!(), v);
                    if op == op::GET_METHOD_IC || op == op::GET_THIS_METHOD_IC {
                        set_reg!(a!() + 1, obj);
                    } else if !SINGLE {
                        // A chained read consumes the value we just stored.
                        // A miss starts at the second property with its base live.
                        narrow!(ops[pc], next, dst, src, site);
                        if matches!(next, op::GET_PROP_IC | op::GET_METHOD_IC) && src as usize == a!() {
                            let member = member!(v, site.into(), pc);
                            set_reg!(dst as usize, member);
                            if next == op::GET_METHOD_IC { set_reg!(dst as usize + 1, v); }
                            pc += 1;
                        }
                    }
                    if !SINGLE {
                        narrow!(ops[pc], next, dst, window, argc);
                        if next == op::CALL {
                            pc += 1;
                            invoke!(false, dst as usize, window as usize, argc as usize);
                        }
                    }
                }
                op::SET_PROP_IC | op::SET_THIS_PROP_IC => {
                    let (obj, ic, val) = if op == op::SET_THIS_PROP_IC {
                        (regs.this(), bx!() as u16, reg!(a!()))
                    } else {
                        (reg!(a!()), c!() as u16, reg!(b!()))
                    };
                    captures = &[];
                    if ic_set_prop_fast(&mut vm.heap, func_id, ic, obj, val) {
                        sites = &vm.heap.ic_tables[func_id.0 as usize];
                    } else {
                        let atom = code.ic_atoms[ic as usize];
                        if !matches!(whole!(set_cached_prop(vm, func_id, ic, atom, obj, val)), Some(SetHit::Stored)) {
                            return Ok(WindowExit::Boundary(pc - words, fuel));
                        }
                    }
                }
                op::GET_ELEM => {
                    let (obj, key) = (reg!(b!()), reg!(c!()));
                    match dense_elem(&vm.heap, obj, key) {
                        Some(v) => set_reg!(a!(), v),
                        None if obj.is_hole() && code.argument_register(b!()) => {
                            let v = argument!(key.as_int().map(|i| i as usize));
                            set_reg!(a!(), v);
                        }
                        None => {
                            let Some(v) = plain_elem::<false, false>(&vm.heap, &vm.atoms, obj, key) else {
                                return Ok(WindowExit::Boundary(pc - words, fuel));
                            };
                            set_reg!(a!(), v);
                        }
                    }
                    add_next!();
                }
                op::SET_ELEM => {
                    let (obj, key, val) = (reg!(a!()), reg!(b!()), reg!(c!()));
                    captures = &[];
                    if set_dense_elem(&mut vm.heap, obj, key, val) {
                        sites = &vm.heap.ic_tables[func_id.0 as usize];
                    } else if !whole!(set_plain_elem(vm, obj, key, val)) {
                        return Ok(WindowExit::Boundary(pc - words, fuel));
                    }
                }
                DELETE_ELEM => {
                    let (obj, key) = (reg!(b!()), reg!(c!()));
                    if !whole!(vm.plain_delete_elem(obj, key)) {
                        return Ok(WindowExit::Boundary(pc - words, fuel));
                    }
                    set_reg!(a!(), JsValue::TRUE);
                }
                op::ADD => arithmetic!(O::Add, reg!(c!())),
                op::SUB => arithmetic!(O::Sub, reg!(c!())),
                op::MUL => {
                    arithmetic!(O::Mul, reg!(c!()));
                    add_next!();
                }
                op::DIV => arithmetic!(O::Div, reg!(c!())),
                op::ADD_I8 => arithmetic!(O::Add, JsValue::from_i32(c!() as u8 as i8 as i32)),
                op::ADD_K => arithmetic!(O::Add, code.consts[c!()]),
                op::REM => {
                    let (x, y) = (reg!(b!()), reg!(c!()));
                    let r = match JsValue::both_ints(x, y) {
                        // The remainder of a negative number can be -0.
                        Some((x, y)) if x >= 0 && y > 0 => JsValue::from_i32(x % y),
                        _ => coerce!(self.arith(O::Rem, x, y)),
                    };
                    set_reg!(a!(), r);
                }
                op::INC_DEC => {
                    let mut x = reg!(b!());
                    let (inc, form) = (c!() as u8 & 1 == inc_dec::INC, c!() as u8 & !1);
                    if form == inc_dec::POST_INC && x.as_number().is_none() {
                        x = coerce!(self.unary(UnaryOp::ToNumeric, x));
                        // Stepping a bigint allocates: the old one stays rooted.
                        set_reg!(a!(), x);
                    }
                    let r = match x.as_int().and_then(|i| i.checked_add(if inc { 1 } else { -1 })) {
                        Some(i) => JsValue::from_i32(i),
                        None => match x.as_number() {
                            Some(n) => JsValue::number(if inc { n + 1.0 } else { n - 1.0 }),
                            None => coerce!(self.unary(if inc { UnaryOp::Inc } else { UnaryOp::Dec }, x)),
                        },
                    };
                    if form != inc_dec::INC {
                        set_reg!(b!(), r);
                        set_reg!(a!(), x);
                    } else {
                        set_reg!(a!(), r);
                    }
                    // A subscript often follows a counter update. Read the
                    // committed registers, including aliases. Leave the pc
                    // on the read until a dense element has answered it.
                    if !SINGLE {
                        narrow!(ops[pc], next, dst, arr, idx);
                        if next == op::GET_ELEM {
                            let obj = reg!(arr as usize);
                            let key = reg!(idx as usize);
                            if let Some(v) = dense_elem(&vm.heap, obj, key) {
                                set_reg!(dst as usize, v);
                                pc += 1;
                                add_next!();
                            }
                        }
                    }
                }
                op::BIT_AND => bitwise!(bit_imm::AND, reg!(c!())),
                op::BIT_OR => bitwise!(bit_imm::OR, reg!(c!())),
                op::BIT_XOR => bitwise!(bit_imm::XOR, reg!(c!())),
                op::SHL => bitwise!(bit_imm::SHL, reg!(c!())),
                op::SHR => bitwise!(bit_imm::SHR, reg!(c!())),
                op::USHR => bitwise!(bit_imm::USHR, reg!(c!())),
                op::BIT_AND_K => bitwise!(bit_imm::AND, code.consts[c!()]),
                op::BIT_IMM => {
                    let x = reg!(b!());
                    let (sub, k) = bit_imm::unpack(c!() as u8);
                    let r = match int_operand(x) {
                        Some(x) => int_bitwise(sub, x, k),
                        None => coerce!(self.arith(bitwise_opcode(sub), x, JsValue::from_i32(k))),
                    };
                    set_reg!(a!(), r);
                    add_next!();
                }
                op::NEG => {
                    let x = reg!(b!());
                    let r = match x.as_int() {
                        Some(i) if i != 0 && i != i32::MIN => JsValue::from_i32(-i),
                        _ => match x.as_number() {
                            Some(n) => JsValue::number(-n),
                            None => coerce!(self.unary(UnaryOp::Neg, x)),
                        },
                    };
                    set_reg!(a!(), r);
                }
                op::UNARY_MISC => {
                    let x = reg!(b!());
                    let r = match c!() as u8 {
                        unary_misc::NOT => JsValue::from_bool(!whole!(vm.truthy(x))),
                        unary_misc::TYPEOF => whole!(vm.jit_typeof(x)),
                        unary_misc::BIT_NOT => match int_operand(x) {
                            Some(i) => JsValue::from_i32(!i),
                            None => coerce!(self.unary(UnaryOp::BitNot, x)),
                        },
                        sub => {
                            if x.is_number() {
                                x
                            } else {
                                let op = if sub == unary_misc::POS { UnaryOp::Pos } else { UnaryOp::ToNumeric };
                                coerce!(self.unary(op, x))
                            }
                        }
                    };
                    set_reg!(a!(), r);
                }
                op::STRICT_EQ => {
                    let eq = strict_equal!(reg!(b!()), reg!(c!()));
                    set_reg!(a!(), JsValue::from_bool(eq));
                }
                op::STRICT_NEQ => {
                    let eq = strict_equal!(reg!(b!()), reg!(c!()));
                    set_reg!(a!(), JsValue::from_bool(!eq));
                }
                op::EQ => {
                    let eq = equal!(reg!(b!()), reg!(c!()));
                    set_reg!(a!(), JsValue::from_bool(eq));
                }
                op::NEQ => {
                    let eq = equal!(reg!(b!()), reg!(c!()));
                    set_reg!(a!(), JsValue::from_bool(!eq));
                }
                op::LT => {
                    let r = compare!(O::Lt, reg!(b!()), reg!(c!()));
                    set_reg!(a!(), JsValue::from_bool(r));
                }
                op::LE => {
                    let r = compare!(O::Le, reg!(b!()), reg!(c!()));
                    set_reg!(a!(), JsValue::from_bool(r));
                }
                op::GT => {
                    let r = compare!(O::Gt, reg!(b!()), reg!(c!()));
                    set_reg!(a!(), JsValue::from_bool(r));
                }
                op::GE => {
                    let r = compare!(O::Ge, reg!(b!()), reg!(c!()));
                    set_reg!(a!(), JsValue::from_bool(r));
                }
                COPY_DATA_PROPS => {
                    let (target, source) = (reg!(a!()), reg!(b!()));
                    if !whole!(vm.plain_spread(target, source, c!() as u32, &mut fuel)) {
                        return Ok(WindowExit::Boundary(pc - words, fuel));
                    }
                }
                FOR_IN_INIT => {
                    let obj = reg!(b!());
                    let Some(keys) = whole!(vm.plain_for_in_keys(obj, &mut fuel)) else {
                        return Ok(WindowExit::Boundary(pc - words, fuel));
                    };
                    set_reg!(a!(), keys);
                }
                // The narrow register window includes r256 but not r257.
                FOR_IN_NEXT if SINGLE || rb < u8::MAX => {
                    let state = b!();
                    let (obj, keys, index) = (reg!(state), reg!(state + 1), reg!(state + 2));
                    let Some(k) = whole!(vm.plain_for_in_next(obj, keys, index, &mut fuel)) else {
                        return Ok(WindowExit::Boundary(pc - words, fuel));
                    };
                    if k.is_undefined() {
                        pc += c!();
                    } else {
                        set_reg!(state + 2, JsValue::from_i32(index.as_int().unwrap() + 1));
                        set_reg!(a!(), k);
                    }
                }
                IN => {
                    let (key, obj) = (reg!(b!()), reg!(c!()));
                    let Some(v) = plain_elem::<true, false>(&vm.heap, &vm.atoms, obj, key) else {
                        return Ok(WindowExit::Boundary(pc - words, fuel));
                    };
                    set_reg!(a!(), v);
                }
                op::INSTANCEOF => {
                    let (x, y) = (reg!(b!()), reg!(c!()));
                    let r = match whole!(vm.plain_instance_of(x, y, &mut fuel)) {
                        Some(r) => r,
                        None => coerce!(self.instance_of(x, y)),
                    };
                    set_reg!(a!(), JsValue::from_bool(r));
                }
                op::JMP => jump!(sj!()),
                op::JMP_BACK => {
                    edge!();
                    check_fuel!(vm, registers!());
                    jump_back!(sj!());
                }
                op::JMP_FALSE => {
                    if !truthy!() {
                        jump!(sbx!());
                    }
                }
                op::JMP_TRUE => {
                    if truthy!() {
                        jump!(sbx!());
                    }
                }
                op::JMP_NULLISH => {
                    if reg!(a!()).is_nullish() {
                        jump!(sbx!());
                    }
                }
                op::JMP_NOT_NULLISH => {
                    if !reg!(a!()).is_nullish() {
                        jump!(sbx!());
                    }
                }
                op::JMP_NOT_UNDEF => {
                    if !reg!(a!()).is_undefined() {
                        jump!(sbx!());
                    }
                }
                op::JMP_FALSE_LT => {
                    if !compare!(O::Lt, reg!(a!()), reg!(b!())) {
                        jump!(c!());
                    }
                }
                op::JMP_FALSE_LE => {
                    if !compare!(O::Le, reg!(a!()), reg!(b!())) {
                        jump!(c!());
                    }
                }
                op::JMP_FALSE_GT => {
                    if !compare!(O::Gt, reg!(a!()), reg!(b!())) {
                        jump!(c!());
                    }
                }
                op::JMP_FALSE_GE => {
                    if !compare!(O::Ge, reg!(a!()), reg!(b!())) {
                        jump!(c!());
                    }
                }
                op::JMP_FALSE_EQ => {
                    if !equal!(reg!(a!()), reg!(b!())) {
                        jump!(c!());
                    }
                }
                op::JMP_FALSE_NEQ => {
                    if equal!(reg!(a!()), reg!(b!())) {
                        jump!(c!());
                    }
                }
                op::JMP_FALSE_STRICT_EQ => {
                    if !strict_equal!(reg!(a!()), reg!(b!())) {
                        jump!(c!());
                    }
                }
                op::JMP_FALSE_STRICT_NEQ => {
                    if strict_equal!(reg!(a!()), reg!(b!())) {
                        jump!(c!());
                    }
                }
                op::INC_JMP_BACK_LT => counted_up!(O::Lt),
                op::INC_JMP_BACK_LE => counted_up!(O::Le),
                op::DEC_JMP_BACK_GE0 => {
                    edge!();
                    let next = step!(checked_sub, -, UnaryOp::Dec);
                    if compare!(O::Ge, next, JsValue::from_i32(0)) {
                        check_fuel!(vm, registers!());
                        jump_back!(-(b!() as isize));
                    }
                }
                GET_ITERATOR if c!() == 0 => {
                    let source = reg!(b!());
                    let Some((iter, next)) = whole!(vm.plain_array_iterator(source)) else {
                        return Ok(WindowExit::Boundary(pc - words, fuel));
                    };
                    set_reg!(a!(), iter);
                    set_reg!(a!() + 1, next);
                }
                ITER_NEXT if !SINGLE => {
                    let record = crate::builtins::iterator::IteratorRecord { object: reg!(b!()), next: reg!(b!() + 1) };
                    let item = slow!(record.step(self));
                    set_reg!(a!(), item.unwrap_or(JsValue::UNDEFINED));
                    set_reg!(a!() + 1, JsValue::from_bool(item.is_none()));
                }
                CLASS_OP if !SINGLE => match c!() as u8 {
                    class_op::INIT_INSTANCE_FIELDS => {
                        let ctor = reg!(b!()).as_obj().expect("class constructor");
                        if vm.heap.closure_field_init(ctor).is_some() { return Ok(WindowExit::Boundary(pc - words, fuel)); }
                    }
                    class_op::BIND_THIS if reg!(a!()).is_hole() => set_reg!(a!(), reg!(b!())),
                    class_op::SUPER_CTOR => {
                        let ctor = vm.heap.obj(reg!(b!()).as_obj().expect("class constructor"));
                        if matches!(ctor.kind, ObjectKind::Proxy { .. }) { return Ok(WindowExit::Boundary(pc - words, fuel)); }
                        set_reg!(a!(), ctor.proto().map_or(JsValue::NULL, JsValue::from_obj));
                    }
                    _ => return Ok(WindowExit::Boundary(pc - words, fuel)),
                },
                TAIL_CALL if !SINGLE => {
                    sync_out!();
                    let Some(func) = self.try_window_tail_call(base as usize + b!(), c!())? else {
                        return Ok(WindowExit::Boundary(pc - words, fuel));
                    };
                    // Replacing a frame keeps its base and depth. Its captures,
                    // constants and ICs belong to the new closure.
                    function!(func);
                    if fuel & SAFEPOINT_POLL_MASK <= u64::from(self.vm.heap.safepoint_threshold.get())
                        || !self.vm.stay_in_window(func) {
                        return Ok(WindowExit::Enter(fuel));
                    }
                    fuel -= 1;
                    pc = 0;
                    registers!();
                }
                op::CALL => invoke!(false, a!(), b!(), c!()),
                op::CONSTRUCT => invoke!(true, a!(), b!(), c!()),
                op::TO_ELEM_KEY => {
                    let (obj, key) = (reg!(b!()), reg!(c!()));
                    // A nonnegative int32 is already a canonical index.
                    let k = if obj.is_object() && key.as_int().is_some_and(|i| i >= 0) {
                        key
                    } else {
                        coerce!(self.to_elem_key_val(obj, key))
                    };
                    set_reg!(a!(), k);
                }
                op::RET | op::RET_UNDEF => {
                    let result = if op == op::RET { reg!(a!()) } else { JsValue::UNDEFINED };
                    if SINGLE || fi == entry || vm.frames[fi - 1].pc == 0 || !vm.resume_caller(fi, code, result) {
                        return Ok(WindowExit::Return(result, fuel));
                    }
                    fi -= 1;
                    let frame = &vm.frames[fi];
                    base = frame.base;
                    pc = frame.pc as usize;
                    let next = frame.func;
                    function!(next);
                    registers!();
                }
                _ => return Ok(WindowExit::Boundary(pc - words, fuel)),
            }
            if SINGLE {
                sync_out!();
                return Ok(WindowExit::Stepped);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn finish_return_slow(
        &mut self,
        frame: CallFrame,
        mut result: JsValue,
        code: &FunctionBytecode,
        entry: usize,
    ) -> JsResult<Option<JsValue>> {
        let vm = &mut *self.vm;
        let base = frame.base as usize;
        let this_val = vm.stack[code.this_slot().map_or(base - 1, |i| base + i as usize)];
        if frame.is_construct { vm.observe_constructor(frame.closure, this_val); }
        vm.stack.truncate(base - 2);
        // ECMA-262 §10.2.2 step 12: caller's execution context is restored
        // before derived-constructor return / uninitialized-this errors.
        if frame.is_construct && !result.is_object() {
            vm.switch_realm(frame.caller_realm);
            if code.kind == FuncKind::DerivedConstructor && !result.is_undefined() {
                return Err(vm.type_error("Derived constructors may only return object or undefined"));
            }
            if this_val.is_hole() {
                return Err(vm.reference_error(THIS_MESSAGE));
            }
            result = this_val;
        }
        let res = self.finish_frame(frame.kind, result);
        self.vm.switch_realm(frame.caller_realm);
        let result = res?;
        if self.vm.frames.len() == entry {
            return Ok(Some(result));
        }
        self.vm.deliver(result);
        Ok(None)
    }
}

/// The value adapters of the slow paths, kept out of `run_dispatch`. The
/// operands stay in their registers, so rooted, until the result replaces
/// the destination.
impl JsContext<'_> {
    #[inline(never)]
    fn materialize_arguments(&mut self, code: &FunctionBytecode, fi: usize) {
        let mut aliases = code.deferred_arguments();
        let base = self.vm.frames[fi].base as usize;
        let object = self.build_arguments(decoded(&code.ops, 0).0.b != 0);
        while aliases != 0 {
            self.vm.stack[base + aliases.trailing_zeros() as usize] = object;
            aliases &= aliases - 1;
        }
    }

    /// `x op y` for an arithmetic or bitwise `op`, with string concatenation.
    #[inline(never)]
    fn arith(&mut self, op: O, x: JsValue, y: JsValue) -> JsResult<JsValue> {
        if op == O::Add {
            if let (Some(sx), Some(sy)) = (x.as_str_id(), y.as_str_id()) {
                return self.vm.concat_str_ids(sx, sy);
            }
        }
        self.binary_vals(op, x, y)
    }

    #[inline(never)]
    fn compare(&mut self, op: O, x: JsValue, y: JsValue) -> JsResult<bool> {
        self.compare_vals(op, x, y)
    }

    #[inline(never)]
    fn equality(&mut self, op: O, x: JsValue, y: JsValue) -> JsResult<bool> {
        self.equality_vals(op, x, y)
    }

    #[inline(never)]
    fn unary(&mut self, op: UnaryOp, v: JsValue) -> JsResult<JsValue> {
        self.unary_numeric_val(op, v)
    }

    #[inline(never)]
    fn get_prop_slow(&mut self, func: FuncId, ic: u16, atom: Atom, obj: JsValue, dest: Option<u16>) -> JsResult<Option<JsValue>> {
        match (cached_prop(self.vm, func, ic, atom, obj), dest) {
            // A getter can return straight into the read's destination. Its
            // window starts above all the caller's live registers. Method
            // reads still have to publish the receiver after the callback.
            (Some(GetHit::Getter(g)), Some(dst)) if self.vm.closure_func(g).is_some_and(|f| {
                let code = self.vm.heap.func(f);
                code.calls_inline() && !code.is_leaf()
            }) => {
                self.vm.frames.last_mut().expect("frame").ret_reg = dst;
                self.vm.stack.push(JsValue::from_obj(g));
                self.vm.stack.push(obj);
                let pushed = self.invoke(0, None)?;
                debug_assert!(pushed);
                Ok(None)
            }
            (Some(GetHit::Value(v)), _) => Ok(Some(v)),
            (Some(GetHit::Getter(g)), _) => self.call_cached_accessor(g, obj, &[]).map(Some),
            (None, _) => self.ic_get_prop_miss(func, ic, atom, obj).map(Some),
        }
    }

    #[inline(never)]
    fn set_prop_slow(&mut self, func: FuncId, ic: u16, atom: Atom, obj: JsValue, val: JsValue) -> JsResult<()> {
        match set_cached_prop(self.vm, func, ic, atom, obj, val) {
            Some(SetHit::Stored) => Ok(()),
            Some(SetHit::Setter(s)) => self.call_cached_accessor(s, obj, &[val]).map(|_| ()),
            None => self.ic_set_prop_miss(func, ic, atom, obj, val),
        }
    }

    #[inline(never)]
    fn get_elem(&mut self, obj: JsValue, key: JsValue) -> JsResult<JsValue> {
        self.get_elem_val(obj, key)
    }

    #[inline(never)]
    fn set_elem(&mut self, obj: JsValue, key: JsValue, val: JsValue) -> JsResult<()> {
        self.set_elem_val(obj, key, val)
    }
}

/// The instruction at `pc`, narrow or wide, and its length in words.
#[cold]
#[inline(never)]
fn decoded(ops: &[RegOp], pc: usize) -> (Insn, usize) {
    crate::reg_bytecode::decode(ops, pc).expect("verified bytecode")
}

/// `v` as an int32 when it is a number (`ToInt32`).
#[inline(always)]
fn int_operand(v: JsValue) -> Option<i32> {
    v.as_int().or_else(|| v.as_number().map(f64_to_int32))
}

#[inline(always)]
pub(crate) fn int_operands(x: JsValue, y: JsValue) -> Option<(i32, i32)> {
    JsValue::both_ints(x, y).or_else(|| Some((int_operand(x)?, int_operand(y)?)))
}

// Keep the packed subopcode until coercion needs a full instruction.
#[inline]
fn bitwise_opcode(sub: u8) -> O {
    match sub {
        bit_imm::SHL => O::Shl,
        bit_imm::SHR => O::Shr,
        bit_imm::USHR => O::UShr,
        bit_imm::AND => O::BitAnd,
        bit_imm::OR => O::BitOr,
        _ => O::BitXor,
    }
}

#[inline(always)]
pub(super) fn int_bitwise(op: u8, x: i32, y: i32) -> JsValue {
    match op {
        bit_imm::AND => JsValue::from_i32(x & y),
        bit_imm::OR => JsValue::from_i32(x | y),
        bit_imm::XOR => JsValue::from_i32(x ^ y),
        bit_imm::SHL => JsValue::from_i32(x.wrapping_shl(y as u32 & 31)),
        bit_imm::SHR => JsValue::from_i32(x >> (y as u32 & 31)),
        _ => {
            let n = (x as u32) >> (y as u32 & 31);
            if n <= i32::MAX as u32 { JsValue::from_i32(n as i32) } else { JsValue::from_f64(n as f64) }
        }
    }
}

/// Whether `v == null`.
#[inline(always)]
fn equals_null(heap: &GcHeap, v: JsValue) -> bool {
    match v.as_obj() {
        Some(o) => match heap.obj(o).kind {
            ObjectKind::HtmlDda => true,
            ObjectKind::Proxy { flags, .. } => flags & crate::object_data::PROXY_HTML_DDA != 0,
            _ => false,
        },
        None => v.is_nullish(),
    }
}

/// Probe the megamorphic table, primitive prototypes and indexed storage.
#[inline(never)]
fn cached_prop(vm: &Vm, func: FuncId, ic: u16, atom: Atom, obj: JsValue) -> Option<GetHit> {
    ic_get_prop_cached(vm, func, ic, atom, obj).or_else(|| index_key_get(&vm.heap, atom, obj).map(GetHit::Value))
}

/// Probe the megamorphic table and indexed storage for a write.
#[inline(never)]
fn set_cached_prop(vm: &mut Vm, func: FuncId, ic: u16, atom: Atom, obj: JsValue, val: JsValue) -> Option<SetHit> {
    ic_set_prop_cached(vm, func, ic, atom, obj, val).or_else(|| index_key_set(vm, atom, obj, val).then_some(SetHit::Stored))
}

/// An element that a dense array holds.
#[inline(always)]
fn dense_elem(heap: &GcHeap, obj: JsValue, key: JsValue) -> Option<JsValue> {
    let (o, i) = (obj.as_obj()?, key.as_int()?);
    let ObjectKind::Array(a) = heap.objects.get(o.0)?.kind else { return None };
    // A negative index is past the end, too.
    heap.arrays.get(a.0)?.elements.get(i as usize).copied().filter(|v| !v.is_hole())
}

/// Overwrites an element that a dense array holds.
#[inline(always)]
fn set_dense_elem(heap: &mut GcHeap, obj: JsValue, key: JsValue, val: JsValue) -> bool {
    let (Some(o), Some(i)) = (obj.as_obj(), key.as_int()) else { return false };
    let Some(&ObjectKind::Array(a)) = heap.objects.get(o.0).map(|o| &o.kind) else { return false };
    if val.is_hole() { return false; }
    heap.arrays.get_mut(a.0).is_some_and(|arr| arr.overwrite(i as usize, val))
}

/// A computed read and `in` share the shape walk. Only the read needs
/// the slot, so checking for a getter never calls it. An uninterned
/// name still needs the entire chain checked for traps.
#[inline(never)]
fn plain_elem<const HAS: bool, const JIT: bool>(heap: &GcHeap, atoms: &AtomTable, obj: JsValue, key: JsValue) -> Option<JsValue> {
    let receiver = obj.as_obj()?;
    let atom = key.lookup_key(heap, atoms)?;
    let mut id = receiver;
    loop {
        let o = heap.obj(id);
        if o.is_exotic() {
            let ObjectKind::Array(a) = o.kind else {
                return if !HAS && id == receiver { fast_get_elem(heap, obj, key) } else { None };
            };
            let array = heap.arrays.get_live(a.0);
            if atom == Some(Atom::LENGTH) {
                return Some(if HAS { JsValue::TRUE } else { JsValue::from_u32(array.len) });
            }
            if let Some(i) = atom.and_then(Atom::as_index).filter(|&i| (i as usize) < array.elements.len()) {
                // Only a GetElem receiver's native view is refreshed after
                // borrowing its elements. Other views may still be writable.
                if JIT && (HAS || id != receiver) { return None; }
                let v = array.elements[i as usize];
                if !v.is_hole() { return Some(if HAS { JsValue::TRUE } else { v }); }
            }
        }
        if let Some(i) = atom.and_then(|atom| heap.shapes.get(o.shape()).find(atom)) {
            if HAS { return Some(JsValue::TRUE); }
            let v = o.get_slot_raw(i);
            return (!v.is_hole() && v.as_accessor().is_none()).then_some(v);
        }
        let Some(proto) = o.proto() else { return Some(if HAS { JsValue::FALSE } else { JsValue::UNDEFINED }) };
        id = proto;
    }
}

#[inline(never)]
fn set_plain_elem(vm: &mut Vm, obj: JsValue, key: JsValue, val: JsValue) -> bool {
    if key.is_int() && fast_set_elem(vm, obj, key, val) { return true; }
    let Some(id) = obj.as_obj() else { return false };
    let o = vm.heap.obj(id);
    if o.is_exotic() && !matches!(o.kind, ObjectKind::Array(_)) { return false; }
    let Some(Some(atom)) = key.lookup_key(&vm.heap, &vm.atoms) else { return false };
    let shape = vm.heap.shapes.get(o.shape());
    let Some(i) = shape.find(atom) else {
        // A computed store can introduce a field just like a named store.
        // Exotic semantics and epoch changes need a synchronized frame.
        if o.is_exotic() || !o.extensible() || o.is_proto() || id == vm.global
            || !super::ic_ops::proto_chain_clear_for_add(vm, o.proto(), atom)
        {
            return false;
        }
        vm.append_property(id, o.shape(), atom, PropFlags::DEFAULT, val);
        return true;
    };
    let flags = shape.props[i].flags;
    if !flags.writable() || flags.accessor() || o.get_slot_raw(i).is_hole() { return false; }
    vm.heap.obj_mut(id).set_slot_raw(i, val);
    true
}

/// `obj[0]` parses as a named member with an index key: arrays and typed arrays
/// answer it from their elements, as `GetElem` does.
#[inline]
fn index_key_get(heap: &GcHeap, key: Atom, obj: JsValue) -> Option<JsValue> {
    fast_get_elem(heap, obj, JsValue::from_i32(key.as_index()? as i32))
}

#[inline]
fn index_key_set(vm: &mut Vm, key: Atom, obj: JsValue, val: JsValue) -> bool {
    key.as_index().is_some_and(|i| fast_set_elem(vm, obj, JsValue::from_i32(i as i32), val))
}

#[inline(always)]
fn fast_get_elem(heap: &GcHeap, obj: JsValue, key: JsValue) -> Option<JsValue> {
    let (Some(o), Some(i)) = (obj.as_obj(), key.as_int()) else { return None };
    if i < 0 {
        return None;
    }
    let idx = i as usize;
    match heap.obj(o).kind {
        ObjectKind::Array(a) => heap.arrays.get_live(a.0).elements.get(idx).copied().filter(|v| !v.is_hole()),
        ObjectKind::TypedArray { kind, buffer, byte_offset, len } if !kind.is_bigint() => {
            let data = heap.obj(buffer).kind.buffer()?;
            if data.detached || data.specialized { return None; }
            // A fixed-length view has exactly `len` elements; past them a read is
            // `undefined` and never reaches the prototype chain.
            if idx >= len as usize { return Some(JsValue::UNDEFINED); }
            // Index fixed-width elements in the projected byte slice. The single
            // element bounds check covers every byte, including views with an offset.
            let bytes = data.data.get(byte_offset as usize..)?;
            match kind {
                TypedArrayKind::Int8 => Some(JsValue::from_i32(*bytes.get(idx)? as i8 as i32)),
                TypedArrayKind::Uint8 | TypedArrayKind::Uint8Clamped => Some(JsValue::from_i32(*bytes.get(idx)? as i32)),
                TypedArrayKind::Int16 => Some(JsValue::from_i32(i16::from_ne_bytes(*bytes.as_chunks::<2>().0.get(idx)?) as i32)),
                TypedArrayKind::Uint16 => Some(JsValue::from_i32(u16::from_ne_bytes(*bytes.as_chunks::<2>().0.get(idx)?) as i32)),
                TypedArrayKind::Int32 => Some(JsValue::from_i32(i32::from_ne_bytes(*bytes.as_chunks::<4>().0.get(idx)?))),
                TypedArrayKind::Uint32 => {
                    let u = u32::from_ne_bytes(*bytes.as_chunks::<4>().0.get(idx)?);
                    Some(if u <= i32::MAX as u32 { JsValue::from_i32(u as i32) } else { JsValue::from_f64(u as f64) })
                }
                TypedArrayKind::Float32 => Some(JsValue::number(f32::from_ne_bytes(*bytes.as_chunks::<4>().0.get(idx)?) as f64)),
                TypedArrayKind::Float64 => Some(JsValue::number(f64::from_ne_bytes(*bytes.as_chunks::<8>().0.get(idx)?))),
                _ => None,
            }
        }
        _ => None,
    }
}

#[inline(always)]
fn fast_set_elem(vm: &mut Vm, obj: JsValue, key: JsValue, val: JsValue) -> bool {
    let (Some(o), Some(i)) = (obj.as_obj(), key.as_int()) else { return false };
    if i < 0 {
        return false;
    }
    let idx = i as usize;
    let typed = match vm.heap.obj(o).kind {
        ObjectKind::Array(a) => {
            if val.is_hole() { vm.heap.obj_mut(o).shape_flags &= !crate::object_slots::OBJ_FLAG_DENSE_PACKED; }
            let arr = vm.heap.arrays.get_live_mut(a.0);
            if arr.overwrite(idx, val) {
                return true;
            }
            let append = idx == arr.elements.len() && idx == arr.len as usize;
            if (idx >= arr.len as usize && !arr.length_writable)
                || idx > arr.elements.len() + crate::object::ARRAY_GROW_GAP || !vm.can_extend_dense(o)
            { return false; }
            if append {
                let arr = vm.heap.arrays.get_live_mut(a.0);
                if val.needs_gc_mark() { arr.has_gc_refs = true; }
                arr.elements.push(val);
                arr.len += 1;
                vm.heap.note_alloc(8);
                return true;
            }
            // A hole still observes inherited setters and exotic prototypes.
            // On the ordinary chain reuse define_own's gap and GC accounting.
            if vm.heap.obj(o).proto() != Some(vm.realm.array_proto)
                || vm.heap.obj(vm.realm.array_proto).proto() != Some(vm.realm.object_proto)
                || vm.heap.obj(vm.realm.object_proto).proto().is_some()
            { return false; }
            let Some(key) = Atom::from_index(i as u32) else { return false };
            return vm.define_own(o, key, SlotValue::Data(val), PropFlags::DEFAULT);
        }
        ObjectKind::TypedArray { kind, buffer, byte_offset, len }
            if val.is_number() && !kind.is_bigint() && kind != TypedArrayKind::Float16 =>
        {
            (kind, buffer, byte_offset as usize, len as usize)
        }
        _ => return false,
    };
    let (kind, buffer, byte_offset, len) = typed;
    let Some(data) = vm.heap.obj_mut(buffer).kind.buffer_mut() else { return false };
    if data.detached || data.specialized { return false; }
    // Past the end of a fixed-length view a write of a number does nothing and succeeds.
    if idx >= len { return true; }
    let Some(bytes) = data.data.get_mut(byte_offset..) else { return false };
    match kind {
        TypedArrayKind::Int8 | TypedArrayKind::Uint8 => {
            let Some(dst) = bytes.get_mut(idx) else { return false };
            let bits = val.as_int().unwrap_or_else(|| f64_to_int32(val.as_number().unwrap()));
            *dst = bits as u8;
        }
        TypedArrayKind::Uint8Clamped => {
            let Some(dst) = bytes.get_mut(idx) else { return false };
            *dst = match val.as_int() {
                Some(n) => n.clamp(0, 255) as u8,
                None => val.as_number().unwrap().clamp(0.0, 255.0).round_ties_even() as u8,
            };
        }
        TypedArrayKind::Int16 | TypedArrayKind::Uint16 => {
            let Some(dst) = bytes.as_chunks_mut::<2>().0.get_mut(idx) else { return false };
            let bits = val.as_int().unwrap_or_else(|| f64_to_int32(val.as_number().unwrap()));
            *dst = (bits as u16).to_ne_bytes();
        }
        TypedArrayKind::Int32 | TypedArrayKind::Uint32 => {
            let Some(dst) = bytes.as_chunks_mut::<4>().0.get_mut(idx) else { return false };
            let bits = val.as_int().unwrap_or_else(|| f64_to_int32(val.as_number().unwrap()));
            *dst = bits.to_ne_bytes();
        }
        TypedArrayKind::Float32 => {
            let Some(dst) = bytes.as_chunks_mut::<4>().0.get_mut(idx) else { return false };
            *dst = (val.as_number().unwrap() as f32).to_ne_bytes();
        }
        TypedArrayKind::Float64 => {
            let Some(dst) = bytes.as_chunks_mut::<8>().0.get_mut(idx) else { return false };
            *dst = val.as_number().unwrap().to_ne_bytes();
        }
        _ => return false,
    }
    true
}

#[inline(always)]
pub(crate) fn fast_arith(op: O, a: JsValue, b: JsValue) -> Option<JsValue> {
    if let Some((x, y)) = JsValue::both_ints(a, b) {
        return match op {
            O::Add => Some(x.checked_add(y).map_or_else(|| JsValue::from_f64(x as f64 + y as f64), JsValue::from_i32)),
            O::Sub => Some(x.checked_sub(y).map_or_else(|| JsValue::from_f64(x as f64 - y as f64), JsValue::from_i32)),
            O::Mul => match x.checked_mul(y) {
                Some(r) if r != 0 || (x >= 0 && y >= 0) => Some(JsValue::from_i32(r)),
                _ => Some(JsValue::number(x as f64 * y as f64)),
            },
            _ => Some(JsValue::number(x as f64 / y as f64)),
        };
    }
    let (x, y) = (a.as_number()?, b.as_number()?);
    Some(JsValue::number(match op {
        O::Add => x + y,
        O::Sub => x - y,
        O::Mul => x * y,
        _ => x / y,
    }))
}

#[inline(always)]
fn fast_cmp(op: O, a: JsValue, b: JsValue) -> Option<bool> {
    if let Some((x, y)) = JsValue::both_ints(a, b) {
        return Some(match op {
            O::Lt => x < y,
            O::Le => x <= y,
            O::Gt => x > y,
            _ => x >= y,
        });
    }
    let (x, y) = (a.as_number()?, b.as_number()?);
    Some(match op {
        O::Lt => x < y,
        O::Le => x <= y,
        O::Gt => x > y,
        _ => x >= y,
    })
}

/// How the dispatch loop completed a call without the general call path.
enum InlineCall {
    /// The callee's frame, of this function, is pushed and runs next.
    Frame(FuncId),
    /// A leaf callee's result, made without a frame; the call costs the fuel
    /// of this many function entries.
    Returned(JsValue, u8),
    Throw(JsException),
}

/// The call of window `[callee, receiver, args..]` at `func_slot`: a leaf
/// finishes in place, a plain closure gets its frame pushed over the
/// window, a builtin with plain arguments is computed, and anything else
/// (`None`) takes the general call path.
#[inline(never)]
fn try_inline_js_call<const CONSTRUCT: bool>(
    vm: &mut Vm, pc: usize, ret_reg: u16, func_slot: usize, argc: usize, fuel: u64,
) -> Option<InlineCall> {
    let callee = vm.stack[func_slot];
    let oid = callee.as_obj()?;
    let ObjectKind::Closure { func, .. } = vm.heap.obj(oid).kind else {
        if CONSTRUCT { return None; }
        return call_in_place(vm, callee, func_slot, argc, pc as u32, fuel);
    };
    let depth = vm.frames.len();
    if depth >= vm.budget.max_call_depth { return None; }
    if CONSTRUCT {
        if let Some((value, entries)) = vm.construct_leaf(oid, func, func_slot + 2, argc, fuel) {
            return Some(InlineCall::Returned(value, entries));
        }
    }
    let receiver = vm.stack[func_slot + 1];
    let code = vm.heap.func(func);
    if !CONSTRUCT && code.is_leaf() {
        // A cache miss or a due safepoint leaves the call window intact.
        vm.fuel = fuel;
        let args = &vm.stack[func_slot + 2..func_slot + 2 + argc];
        let result = code.leaf().and_then(|leaf| leaf.result(vm, func, None, oid, receiver, args));
        match result {
            Some(LeafResult::Returned { value, entries }) => return Some(InlineCall::Returned(value, entries)),
            Some(LeafResult::Store { ic, target, value, entries }) => {
                // Commit only a guarded own-data overwrite.
                return ic_set_prop_fast(&mut vm.heap, func, ic, target, value)
                    .then_some(InlineCall::Returned(JsValue::UNDEFINED, entries));
            }
            _ => {}
        }
    }
    let has_sites = !code.ic_atoms.is_empty();
    let entry = CallEntry::of(code);
    push_call_frame(vm, depth - 1, pc, ret_reg, entry, oid, func, receiver, func_slot, argc, CONSTRUCT)?;
    if has_sites { vm.heap.ensure_ic_table(func); }
    Some(InlineCall::Frame(func))
}

/// The result of a builtin that its window of `argc` arguments lets the VM compute in place.
#[inline(never)]
fn call_in_place(vm: &mut Vm, callee: JsValue, func_slot: usize, argc: usize, pc: u32, fuel: u64) -> Option<InlineCall> {
    if argc == 1 && callee == JsValue::from_obj(vm.realm.regexp_exec) && vm.native_depth < MAX_NATIVE_DEPTH {
        let ObjectKind::NativeFn { func, .. } = vm.heap.obj(vm.realm.regexp_exec).kind else { return None };
        if let Some(result) = vm.discarded_exec(func_slot, pc, vm.natives[func.0 as usize]) {
            return Some(match result {
                Ok(v) => InlineCall::Returned(v, 0),
                Err(e) => InlineCall::Throw(e),
            });
        }
    }
    if let Some(value) = vm.jit_fast_numeric_call(callee, &vm.stack[func_slot + 2..func_slot + 2 + argc]) {
        return Some(InlineCall::Returned(value, 0));
    }
    if argc > 2 { return None; }
    // Copy the argument suffix before the builtin takes a mutable VM.
    let end = func_slot + 2 + argc;
    let pair = [vm.stack[end - 2], vm.stack[end - 1]];
    let (value, ticks) = vm.jit_builtin_call(callee, vm.stack[func_slot + 1], &pair[2 - argc..], fuel)?;
    Some(InlineCall::Returned(value, ticks))
}

/// What pushing a frame reads of the callee's code.
#[derive(Clone, Copy)]
struct CallEntry {
    call: u8,
    const_regs: u8,
    param_count: u16,
    frame_size: u16,
    const_base: u16,
}

impl CallEntry {
    #[inline(always)]
    fn of(code: &FunctionBytecode) -> Self {
        Self {
            call: code.call,
            const_regs: code.const_regs,
            param_count: code.param_count,
            frame_size: code.frame_size,
            const_base: code.const_base,
        }
    }
}

/// Pushes the frame of closure `oid` over the call window at `func_slot`,
/// the caller `fi` waiting at `pc` for the result in `ret_reg`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn push_call_frame(
    vm: &mut Vm,
    fi: usize,
    pc: usize,
    ret_reg: u16,
    code: CallEntry,
    oid: ObjId,
    func: FuncId,
    receiver: JsValue,
    func_slot: usize,
    argc: usize,
    construct: bool,
) -> Option<()> {
    // Only the general call path switches globals and intrinsics. Realm
    // ownership belongs to the closure object, even when code is shared.
    // A stub (no code yet) is compiled there too.
    if code.call & if construct { CALL_CONSTRUCTS } else { CALL_INLINE } == 0 || vm.fn_realm(oid) != vm.current_realm {
        return None;
    }
    if code.call & crate::bytecode::CALL_CHECK_CAPTURES != 0 && !vm.jit_closure_ready(oid) { return None; }
    let this = if construct {
        // Only a materialized ordinary prototype is a side-effect-free read.
        // After allocating, commit the frame without another possible miss.
        let proto = vm.ordinary_constructor_slot(oid)?.as_obj()?;
        vm.new_constructor_this(oid, proto)
    } else {
        vm.inline_receiver(receiver, code.call & CALL_RAW_THIS != 0)?
    };
    if construct || this != receiver { vm.stack.slots()[func_slot + 1] = this; }
    let caller = &mut vm.frames[fi];
    caller.pc = pc as u32;
    caller.ret_reg = ret_reg;
    let base = func_slot + 2;
    let params = code.param_count as usize;
    // What `f.arguments` and an arguments object of the callee read.
    let keeps_args = code.call & CALL_KEEPS_ARGS != 0;
    let (args_start, args_len) = if code.call & CALL_SAVES_ARGS != 0 || keeps_args && argc > params {
        vm.save_args(base, argc)
    } else {
        (u32::MAX, if keeps_args { argc as u32 } else { 0 })
    };
    let consts = base + code.const_base as usize;
    vm.stack.set_len(base + code.frame_size as usize);
    vm.stack.clear(base + argc.min(params), consts);
    if code.const_regs != 0 {
        let source = &vm.heap.func(func).consts;
        let first = source.len() - code.const_regs as usize;
        vm.stack.load(consts, &source[first..]);
    }
    vm.frames.push(CallFrame {
        kind: FrameKind::Normal,
        func,
        closure: oid,
        caller_realm: vm.current_realm,
        is_construct: construct,
        native_retired: false,
        pc: 0,
        base: base as u32,
        frame_size: code.frame_size,
        ret_reg: 0,
        args_start,
        args_len,
        new_target: if construct { JsValue::from_obj(oid) } else { JsValue::UNDEFINED },
    });
    Some(())
}

impl Vm {
    /// What returning from `frame` undoes: its saved arguments, its captured
    /// registers and, if the callee was of another realm, that.
    fn leave_frame(&mut self, frame: &CallFrame) {
        self.exit_scope(frame.caller_realm, frame.args_start, frame.base);
    }

    /// Deliver a plain return into the suspended caller's register window.
    /// The entry frame, realm switches and derived constructors use finish_return_slow.
    #[inline(never)]
    fn resume_caller(&mut self, fi: usize, code: &FunctionBytecode, result: JsValue) -> bool {
        let frame = &self.frames[fi];
        if frame.kind != FrameKind::Normal || frame.caller_realm != self.current_realm
            || frame.is_construct && (code.kind == FuncKind::DerivedConstructor || code.this_slot().is_some())
        {
            return false;
        }
        let base = frame.base;
        let construct = frame.is_construct;
        let closure = frame.closure;
        self.exit_scope(self.current_realm, frame.args_start, base);
        self.frames.truncate(fi);
        if construct { self.observe_constructor(closure, self.stack[base as usize - 1]); }
        let out = if construct && !result.is_object() { self.stack[base as usize - 1] } else { result };
        let frame = &self.frames[fi - 1];
        self.stack.set_len(frame.base as usize + frame.frame_size as usize);
        self.stack[frame.base as usize + frame.ret_reg as usize] = out;
        true
    }

    #[inline]
    fn exit_scope(&mut self, caller_realm: RealmId, args_start: u32, base: u32) {
        if !self.realms.is_empty() && caller_realm != self.current_realm {
            self.switch_realm(caller_realm);
        }
        if args_start != u32::MAX {
            self.saved_args.truncate(args_start as usize);
        }
        if !self.open_upvalues.is_empty() {
            self.close_upvalues(base as usize);
        }
    }

    /// Leaves the innermost frame, which its native caller pops. Doing it
    /// again when an interpreted caller does changes nothing.
    #[inline]
    pub fn jit_leave_frame(&mut self) {
        let frame = self.frames.last().expect("frame");
        self.exit_scope(frame.caller_realm, frame.args_start, frame.base);
    }

    /// A tail transfer keeps the caller's realm and return address.
    /// Close cells before the callee overwrites this register window.
    pub fn jit_close_frame_cells(&mut self) {
        let base = self.frames.last().expect("frame").base;
        self.close_upvalues(base as usize);
    }

    /// Keeps the `argc` arguments of the innermost frame for its `arguments`.
    #[inline]
    pub fn jit_save_args(&mut self, argc: usize) {
        let base = self.frames.last().expect("frame").base as usize;
        let (start, len) = self.save_args(base, argc);
        let frame = self.frames.last_mut().expect("frame");
        (frame.args_start, frame.args_len) = (start, len);
    }

    /// Undefines the registers of the innermost frame that its `argc` arguments leave unwritten.
    pub fn jit_clear_registers(&mut self, argc: usize) {
        let frame = self.frames.last().expect("frame");
        let (base, code) = (frame.base as usize, self.heap.func(frame.func));
        self.stack.clear(base + argc.min(code.param_count as usize), base + code.const_base as usize);
    }

    /// The realm's intrinsic Array normally has a fixed prototype.
    /// Hosts can replace even non-configurable properties.
    #[inline]
    pub(super) fn can_make_empty_array(&self, ctor: ObjId) -> bool {
        self.native_depth < MAX_NATIVE_DEPTH && self.is_array_constructor(ctor)
            && self.jit_own_prototype(ctor) == Some(self.realm.array_proto)
    }

    #[inline]
    pub fn jit_empty_array(&mut self, callee: JsValue, free: &mut crate::jit::JitFreeList) -> Option<JsValue> {
        if !self.can_make_empty_array(callee.as_obj()?) { return None; }
        let value = free.array(self, Vec::new());
        self.arm_pending_safepoint();
        Some(JsValue::from_obj(value))
    }

    /// A native `new` with its arguments in the caller's window. A completed
    /// constructor returns the object. Otherwise leave a receiver in the
    /// window for the compiled body, or decline without changing the window.
    #[inline]
    pub fn jit_construct(&mut self, window: usize, argc: usize) -> Option<JsValue> {
        if self.frames.len() >= self.budget.max_call_depth { return None; }
        let callee = self.stack[window].as_obj()?;
        let ObjectKind::Closure { func, .. } = self.heap.obj(callee).kind else { return None };
        if let Some((result, entries)) = self.construct_leaf(callee, func, window + 2, argc, self.fuel) {
            self.fuel -= u64::from(entries);
            return Some(result);
        }
        // A new plan can have charged the heap. Leave the allocation to
        // the interpreter when entry must poll after making the receiver.
        if !self.heap.func(func).constructs_inline() || self.jit_safepoint_threshold() != 0
            || self.heap.allocated_bytes.saturating_add(crate::gc::OBJECT_BYTES) >= self.heap.next_gc_threshold
        {
            return None;
        }
        self.stack[window + 1] = self.jit_construct_receiver(callee)?;
        Some(JsValue::UNDEFINED)
    }

    /// The receiver `new callee()` makes when reading the prototype cannot run script.
    #[inline]
    pub fn jit_construct_receiver(&mut self, callee: ObjId) -> Option<JsValue> {
        // Adding static fields changes the constructor shape. Its own
        // prototype can still be read without invoking user code.
        let proto = self.ordinary_constructor_slot(callee).and_then(JsValue::as_obj)
            .or_else(|| self.jit_own_prototype(callee))?;
        Some(self.new_constructor_this(callee, proto))
    }

    #[inline]
    fn jit_own_prototype(&self, callee: ObjId) -> Option<ObjId> {
        let obj = self.heap.obj(callee);
        if obj.is_exotic() { return None; }
        let shape = self.heap.shapes.get(obj.shape());
        let slot = shape.find(Atom::PROTOTYPE)?;
        if shape.props[slot].flags.accessor() { return None; }
        obj.get_slot_raw(slot).as_obj()
    }

    /// Whether `callee` is a `Math` function that can be computed in place.
    pub fn jit_is_numeric_callee(&self, callee: JsValue) -> bool {
        crate::builtins::math::is_numeric(self, callee)
    }

    /// Whether `callee` is another builtin with plain calls that `jit_call_in_place` completes.
    pub fn jit_is_in_place_callee(&self, callee: JsValue) -> bool {
        crate::builtins::in_place::is_in_place(self, callee)
    }

    /// The result of calling the builtin `callee` on `args`, when that runs no
    /// script, throws nothing and needs no call.
    #[inline]
    pub fn jit_call_in_place(&mut self, callee: JsValue, this: JsValue, args: &[JsValue]) -> Option<JsValue> {
        let (value, ticks) = self.jit_builtin_call(callee, this, args, self.fuel)?;
        self.fuel -= u64::from(ticks);
        Some(value)
    }

    /// Callers holding their own fuel counter must debit the returned ticks.
    #[inline]
    pub fn jit_builtin_call(&mut self, callee: JsValue, this: JsValue, args: &[JsValue], fuel: u64) -> Option<(JsValue, u8)> {
        crate::builtins::in_place::call_in_place(self, callee, this, args, fuel)
    }

    /// The string `typeof v`.
    #[inline]
    pub fn jit_typeof(&self, v: JsValue) -> JsValue {
        self.realm.typeof_names[self.typeof_index(v)]
    }

    /// The header of every constructor whose `instanceof` is a walk of prototypes: a closure
    /// with this header has only the default properties, and `prototype` in slot 2.
    #[inline]
    pub fn jit_constructor_header(&self) -> u64 {
        let usable = self.native_depth < MAX_NATIVE_DEPTH;
        if usable { crate::jit::shape_header(self.realm.function_proto, self.realm.ctor_shape) } else { u64::MAX }
    }

    /// Materialize an already entered, guarded call. The native caller
    /// published its original operand window, including any extra arguments.
    #[cold]
    #[inline(never)]
    pub fn jit_restore_call(&mut self, next: u32, dest: u16, window: u16, argc: u16) {
        let fi = self.frames.len() - 1;
        let slot = self.frames[fi].base as usize + usize::from(window);
        let id = self.stack[slot].as_obj().expect("guarded closure");
        let func = self.closure_func(id).expect("guarded function");
        let code = CallEntry::of(self.heap.func(func));
        let receiver = self.stack[slot + 1];
        push_call_frame(self, fi, next as usize, dest, code, id, func, receiver, slot, usize::from(argc), false)
            .expect("guarded call window");
    }

    /// Rewrites the constant registers of the innermost frame, which native
    /// code does not read.
    pub fn jit_load_const_regs(&mut self) {
        let frame = self.frames.last().expect("frame");
        self.heap.func(frame.func).load_const_regs(&mut self.stack[frame.base as usize..]);
    }

    /// The lowest address the native stack may reach in this host entry.
    #[inline]
    pub fn jit_native_stack_floor(&self) -> usize {
        let limit = if self.budget.max_native_stack_bytes == 0 { MAX_NATIVE_STACK_BYTES } else { self.budget.max_native_stack_bytes };
        self.native_stack_base.saturating_sub(limit)
    }

    #[inline]
    pub(crate) fn inline_receiver(&self, receiver: JsValue, raw: bool) -> Option<JsValue> {
        if raw || receiver.is_object() {
            Some(receiver)
        } else if receiver.is_nullish() {
            Some(JsValue::from_obj(self.global_this()))
        } else {
            None
        }
    }

    #[inline]
    pub fn jit_proto_epoch(&self) -> u64 {
        self.proto_epoch
    }

    #[inline]
    pub fn jit_global_epoch(&self) -> u64 {
        self.global_epoch
    }

    #[inline]
    pub fn jit_fast_get_elem(&self, obj: JsValue, key: JsValue) -> Option<JsValue> {
        plain_elem::<false, true>(&self.heap, &self.atoms, obj, key)
    }

    pub fn jit_fast_in(&self, key: JsValue, obj: JsValue) -> Option<JsValue> {
        plain_elem::<true, true>(&self.heap, &self.atoms, obj, key)
    }

    #[inline]
    pub fn jit_fast_set_elem(&mut self, obj: JsValue, key: JsValue, val: JsValue) -> bool {
        set_plain_elem(self, obj, key, val)
    }

    /// Only successful deletes can skip the strict-mode check. Leave
    /// global and prototype epoch changes to the synchronized path.
    pub fn plain_delete_elem(&mut self, obj: JsValue, key: JsValue) -> bool {
        let Some(id) = obj.as_obj() else { return false };
        let o = self.heap.obj(id);
        if id == self.global || o.is_proto() || !matches!(o.kind, ObjectKind::Ordinary) { return false; }
        let Some(atom) = key.lookup_key(&self.heap, &self.atoms) else { return false };
        atom.is_none_or(|a| self.delete_own(id, a))
    }

    /// A `Math` numeric call that `Call` would make on `callee` with `args`,
    /// without entering the interpreter; None for any other call.
    #[inline]
    pub fn jit_fast_numeric_call(&self, callee: JsValue, args: &[JsValue]) -> Option<JsValue> {
        if self.native_depth >= MAX_NATIVE_DEPTH {
            return None;
        }
        crate::builtins::math::numeric_call(self, callee, args)
    }

    #[inline(always)]
    pub fn jit_fast_get_prop(&self, func: FuncId, ic: u16, obj: JsValue) -> Option<JsValue> {
        self.get_prop_at(func, self.heap.ic_tables.get(func.0 as usize)?, ic, obj)
    }

    #[inline(always)]
    pub(crate) fn get_prop_at(&self, func: FuncId, sites: &[IcSite], ic: u16, obj: JsValue) -> Option<JsValue> {
        if let Some(v) = ic_get_prop_fast(&self.heap, sites, ic, obj, self.proto_epoch) { return Some(v); }
        let hit = cached_prop(self, func, ic, self.heap.func(func).ic_atoms[ic as usize], obj);
        // Accessors run via a synchronized interpreter step, where callbacks
        // can re-enter script, collect, switch realms or throw.
        match hit {
            Some(GetHit::Value(v)) => Some(v),
            _ => None,
        }
    }

    #[inline]
    pub fn jit_fast_set_prop(&mut self, func: FuncId, ic: u16, obj: JsValue, val: JsValue) -> bool {
        if ic_set_prop_fast(&mut self.heap, func, ic, obj, val) { return true; }
        let hit = set_cached_prop(self, func, ic, self.heap.func(func).ic_atoms[ic as usize], obj, val);
        matches!(hit, Some(SetHit::Stored))
    }

    #[inline]
    pub fn jit_fast_get_global(&self, func: FuncId, ic: u16) -> Option<JsValue> {
        ic_get_global_fast(&self.heap, &self.global_lex, self.global, self.global_epoch, self.heap.ic_tables.get(func.0 as usize)?, ic)
    }

    /// Rebuild only a plain data binding on an epoch miss. A TDZ,
    /// accessor or unresolved name still runs at the original instruction.
    #[cold]
    #[inline(never)]
    pub fn jit_read_global(&mut self, func: FuncId, ic: u16) -> Option<JsValue> {
        if let Some(v) = self.jit_fast_get_global(func, ic) { return Some(v); }
        let atom = *self.heap.func(func).ic_atoms.get(ic as usize)?;
        let entry = super::ic_ops::build_global_entry(self, atom, false)?;
        *self.heap.ic_site_mut(func, ic) = entry;
        self.jit_fast_get_global(func, ic)
    }

    #[inline]
    pub fn jit_fast_set_global(&mut self, func: FuncId, ic: u16, val: JsValue) -> bool {
        ic_set_global_fast(self, func, ic, val)
    }
}
