//! Hot register-pinned bytecode dispatch loop (`Slice 3`).
//!
//! Active frame state (`fi`, `func_id`, `code`, `base`, `pc`, `fuel`) stays in
//! local variables so LLVM keeps them in registers across iterations. Every
//! throwing path, safepoint, callout, or cold opcode syncs `pc` and `fuel` back
//! to `Vm` via `sync_out!()` before transferring control and reloads via
//! `reload_frame!()` whenever frames or `pc` could have changed.

use super::ops::{TDZ_MESSAGE, THIS_MESSAGE};
use super::*;
use crate::builtins::typed_array::TypedArrayKind;
use crate::ic::{
    ic_define_prop_fast, ic_get_global_fast, ic_get_prop_fast, ic_set_global_fast, ic_set_prop_fast,
};

impl JsContext<'_> {
    pub(super) fn run_inner(&mut self, entry: usize) -> JsResult<JsValue> {
        self.run_dispatch::<false>(entry, 0)
    }

    /// The native slow path shares the interpreter's exact operand, call-site,
    /// exception and root semantics. Return and suspending opcodes stay in the
    /// outer dispatcher. The single-step specialization never enters native code.
    pub fn jit_step(&mut self, pc: u32) -> JsResult<()> {
        self.run_dispatch::<true>(self.vm.frames.len() - 1, pc).map(|_| ())
    }

    pub fn jit_catch(&mut self, fi: usize, e: JsException) -> JsResult<()> {
        if matches!(e, JsException::Thrown(_)) && self.vm.frames.len() == fi + 1
            && self.vm.try_stack.len() > self.vm.frames[fi].try_base as usize {
            self.unwind(e, fi)?;
            Ok(())
        } else {
            Err(e)
        }
    }

    fn run_dispatch<const SINGLE: bool>(&mut self, entry: usize, single_pc: u32) -> JsResult<JsValue> {
        let mut fi = self.vm.frames.len() - 1;
        let mut func_id = self.vm.frames[fi].func;
        let mut code: Rc<FunctionBytecode> = Rc::clone(self.vm.heap.func(func_id));
        let mut base = self.vm.frames[fi].base as usize;
        let mut pc = if SINGLE { single_pc } else { self.vm.frames[fi].pc } as usize;
        let mut fuel = self.vm.fuel;
        self.vm.arm_pending_safepoint();

        macro_rules! sync_out {
            () => {
                self.vm.frames[fi].pc = pc as u32;
                self.vm.fuel = fuel;
            };
        }
        macro_rules! reload_frame {
            (registers) => {
                fi = self.vm.frames.len() - 1;
                let f = &self.vm.frames[fi];
                if f.func != func_id {
                    func_id = f.func;
                    code = Rc::clone(self.vm.heap.func(func_id));
                }
                base = f.base as usize;
                pc = f.pc as usize;
            };
            () => {{
                reload_frame!(registers);
                fuel = self.vm.fuel;
            }};
        }
        macro_rules! check_fuel {
            () => {{
                // The low bits are the countdown to the next cancellation poll.
                // Keeping them in the fuel word also makes callouts a single save/load.
                let fuel_until_safepoint = (fuel & SAFEPOINT_POLL_MASK) as u32;
                if fuel_until_safepoint <= self.vm.heap.safepoint_threshold.get() {
                    sync_out!();
                    self.handle_safepoint()?;
                    fuel = self.vm.fuel;
                } else {
                    fuel -= 1;
                }
            }};
        }

        macro_rules! finish_return {
            ($value:expr) => {{
                let result = $value;
                let frame = self.vm.frames.pop().expect("frame");
                self.vm.try_stack.truncate(frame.try_base as usize);
                if frame.args_start != u32::MAX { self.vm.saved_args.truncate(frame.args_start as usize); }
                if !self.vm.open_upvalues.is_empty() { self.vm.close_upvalues(frame.base as usize); }
                let fast_ret = frame.kind == FrameKind::Normal
                    && self.vm.realms.is_empty()
                    && (!frame.is_construct || (code.kind != FuncKind::DerivedConstructor && frame.this_val.is_object()));
                if fast_ret {
                    let out = if frame.is_construct && !result.is_object() { frame.this_val } else { result };
                    self.vm.stack.truncate(frame.base as usize - 2);
                    if self.vm.frames.len() == entry { self.vm.fuel = fuel; return Ok(out); }
                    self.vm.stack.push(out);
                    reload_frame!(registers);
                } else {
                    self.vm.fuel = fuel;
                    if let Some(done) = self.finish_return_slow(frame, result, &code, entry)? { return Ok(done); }
                    reload_frame!();
                }
            }};
        }

        // A taken backedge and an entered frame are the only dispatch sites.
        // On a side exit the interpreter starts at the published PC exactly once.
        macro_rules! enter_native {
            ($backedge:expr) => {
                if !SINGLE && ($backedge || pc == 0) {
                    while self.vm.jit_backend().is_some() {
                        let Some(native) = self.vm.hot_function(func_id, &code) else { break };
                        sync_out!();
                        let active_ptr = self.vm.heap.push_active_jit(&native);
                        let call_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            native.call(self, fi, pc as u32)
                        }));
                        self.vm.heap.pop_active_jit(active_ptr);
                        drop(native);
                        let call_res = match call_res {
                            Ok(r) => r,
                            Err(payload) => std::panic::resume_unwind(payload),
                        };
                        if let Some(result) = call_res? {
                            fuel = self.vm.fuel;
                            finish_return!(result);
                            break;
                        }
                        let (old_fi, old_func) = (fi, func_id);
                        reload_frame!();
                        if pc != 0 || (fi == old_fi && func_id == old_func) { break; }
                    }
                }
            };
        }

        enter_native!(false);
        loop {
            let op = code.ops[pc];
            pc += 1;
            match op {
                Op::PushConst(i) => {
                    let v = match &code.consts[i as usize] {
                        ConstEntry::Num(n) => JsValue::from_f64(*n),
                        ConstEntry::Str(s) => JsValue::from_str_id(*s),
                        ConstEntry::BigInt(b) => JsValue::from_bigint(*b),
                        ConstEntry::RegExp(_) => unreachable!("regexp constant needs NewRegExp"),
                    };
                    self.vm.stack.push(v);
                }
                Op::PushI32(i) => self.vm.stack.push(JsValue::from_i32(i)),
                Op::PushUndefined => self.vm.stack.push(JsValue::UNDEFINED),
                Op::PushNull => self.vm.stack.push(JsValue::NULL),
                Op::PushTrue => self.vm.stack.push(JsValue::TRUE),
                Op::PushFalse => self.vm.stack.push(JsValue::FALSE),
                Op::PushHole => self.vm.stack.push(JsValue::HOLE),
                Op::PushThisRaw => self.vm.stack.push(self.vm.frames[fi].this_val),
                Op::CheckThis => {
                    if self.vm.stack.last().is_some_and(|v| v.is_hole()) {
                        sync_out!();
                        return Err(self.vm.reference_error(THIS_MESSAGE));
                    }
                }
                Op::PushThis => {
                    let this = self.vm.frames[fi].this_val;
                    if this.is_hole() {
                        sync_out!();
                        return Err(self.vm.reference_error(THIS_MESSAGE));
                    }
                    self.vm.stack.push(this);
                }
                Op::PushNewTarget => self.vm.stack.push(self.vm.frames[fi].new_target),
                Op::PushClosure => self.vm.stack.push(JsValue::from_obj(self.vm.frames[fi].closure)),
                Op::Pop => { self.vm.stack.pop(); }
                Op::Dup => {
                    let v = self.vm.stack[self.vm.stack.len() - 1];
                    self.vm.stack.push(v);
                }
                Op::Dup2 => {
                    let len = self.vm.stack.len();
                    let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    self.vm.stack.extend([a, b]);
                }
                Op::Swap => {
                    let len = self.vm.stack.len();
                    self.vm.stack.swap(len - 2, len - 1);
                }
                Op::Nop => {}
                Op::GetLocal(i) => self.vm.stack.push(self.vm.stack[base + i as usize]),
                Op::GetLocal2(a, b) => {
                    let x = self.vm.stack[base + a as usize];
                    let y = self.vm.stack[base + b as usize];
                    self.vm.stack.push(x);
                    self.vm.stack.push(y);
                }
                Op::SetLocal(i) => {
                    let v = self.vm.stack[self.vm.stack.len() - 1];
                    self.vm.stack[base + i as usize] = v;
                }
                Op::SetLocalPop(i) => {
                    let v = self.vm.stack.pop().expect("value");
                    self.vm.stack[base + i as usize] = v;
                }
                Op::IncLocal(i) | Op::DecLocal(i) => {
                    let idx = base + i as usize;
                    let v = self.vm.stack[idx];
                    let d = if matches!(op, Op::IncLocal(_)) { 1i32 } else { -1i32 };
                    if let Some(r) = v.as_int().and_then(|n| n.checked_add(d)) {
                        self.vm.stack[idx] = JsValue::from_i32(r);
                    } else if let Some(n) = v.as_number() {
                        self.vm.stack[idx] = JsValue::number(n + d as f64);
                    } else {
                        sync_out!();
                        self.vm.stack.push(v);
                        self.unary_numeric(if d > 0 { Op::Inc } else { Op::Dec })?;
                        let r = self.vm.stack.pop().expect("inc/dec result");
                        self.vm.stack[idx] = r;
                        fuel = self.vm.fuel;
                    }
                }
                Op::GetLocalCheckTdz(i) => {
                    let v = self.vm.stack[base + i as usize];
                    if v.is_hole() {
                        sync_out!();
                        return Err(self.vm.reference_error(TDZ_MESSAGE));
                    }
                    self.vm.stack.push(v);
                }
                Op::SetLocalCheckTdz(i) => {
                    if self.vm.stack[base + i as usize].is_hole() {
                        sync_out!();
                        return Err(self.vm.reference_error(TDZ_MESSAGE));
                    }
                    let v = self.vm.stack[self.vm.stack.len() - 1];
                    self.vm.stack[base + i as usize] = v;
                }
                Op::GetUpvalue(i) | Op::GetUpvalueRaw(i) => {
                    let vm = &mut *self.vm;
                    let v = match vm.heap.upvalue(vm.upvalue_id(i)) {
                        Upvalue::Open(at) => vm.stack[at],
                        Upvalue::Closed(v) => v,
                    };
                    if matches!(op, Op::GetUpvalue(_)) && v.is_hole() {
                        sync_out!();
                        return Err(self.vm.reference_error(TDZ_MESSAGE));
                    }
                    self.vm.stack.push(v);
                }
                Op::InitUpvalue(i) | Op::SetUpvalue(i) => {
                    let vm = &mut *self.vm;
                    let id = vm.upvalue_id(i);
                    let v = vm.stack[vm.stack.len() - 1];
                    let old = match vm.heap.upvalue(id) {
                        Upvalue::Open(at) => std::mem::replace(&mut vm.stack[at], v),
                        Upvalue::Closed(old) => { vm.heap.set_upvalue(id, Upvalue::Closed(v)); old }
                    };
                    if old.is_hole() && matches!(op, Op::SetUpvalue(_)) {
                        match vm.heap.upvalue(id) {
                            Upvalue::Open(at) => vm.stack[at] = old,
                            Upvalue::Closed(_) => vm.heap.set_upvalue(id, Upvalue::Closed(old)),
                        }
                        sync_out!();
                        return Err(self.vm.reference_error(TDZ_MESSAGE));
                    }
                }
                Op::CloseUpvalue(i) => {
                    if !self.vm.open_upvalues.is_empty() {
                        self.vm.close_upvalues(base + i as usize);
                    }
                }
                Op::GetGlobalIC(ic) => {
                    let v = match ic_get_global_fast(self.vm, func_id, ic) {
                        Some(v) => v,
                        None => {
                            sync_out!();
                            let v = self.ic_get_global_miss(func_id, ic, code.ic_atoms[ic as usize])?;
                            fuel = self.vm.fuel;
                            v
                        }
                    };
                    self.vm.stack.push(v);
                }
                Op::SetGlobalIC(ic) => {
                    let v = self.vm.stack[self.vm.stack.len() - 1];
                    if !ic_set_global_fast(self.vm, func_id, ic, v) {
                        sync_out!();
                        self.ic_set_global_miss(func_id, ic, code.ic_atoms[ic as usize], v)?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::NewObject => {
                    let o = self.vm.new_object();
                    self.vm.stack.push(JsValue::from_obj(o));
                }
                Op::NewArray(n) => {
                    let elements = if n == 0 { Vec::new() } else {
                        self.vm.stack.split_off(self.vm.stack.len() - n as usize)
                    };
                    let a = self.vm.new_array(elements);
                    self.vm.stack.push(JsValue::from_obj(a));
                }
                Op::GetLocalPropIC(s, ic) => {
                    let obj = self.vm.stack[base + s as usize];
                    let v = match ic_get_prop_fast(&self.vm.heap, &self.vm.mega_cache, func_id, ic, &code.ic_atoms, obj, self.vm.proto_epoch, self.vm.current_realm.0) {
                        Some(v) => v,
                        None => { sync_out!(); let v = self.ic_get_prop_miss(func_id, ic, code.ic_atoms[ic as usize], obj)?; fuel = self.vm.fuel; v }
                    };
                    self.vm.stack.push(v);
                }
                Op::GetPropIC(ic) | Op::GetMethodIC(ic) => {
                    let top = self.vm.stack.len() - 1;
                    let obj = self.vm.stack[top];
                    let v = match ic_get_prop_fast(&self.vm.heap, &self.vm.mega_cache, func_id, ic, &code.ic_atoms, obj, self.vm.proto_epoch, self.vm.current_realm.0) {
                        Some(v) => v,
                        None => { sync_out!(); let v = self.ic_get_prop_miss(func_id, ic, code.ic_atoms[ic as usize], obj)?; fuel = self.vm.fuel; v }
                    };
                    self.vm.stack[top] = v;
                    if matches!(op, Op::GetMethodIC(_)) { self.vm.stack.push(obj); }
                }
                Op::SetPropIC(ic) => {
                    let len = self.vm.stack.len();
                    let (obj, val) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    let vm = &mut *self.vm;
                    if !ic_set_prop_fast(&mut vm.heap, &vm.mega_cache, func_id, ic, &code.ic_atoms, obj, val, vm.proto_epoch) {
                        sync_out!();
                        self.ic_set_prop_miss(func_id, ic, code.ic_atoms[ic as usize], obj, val)?;
                        fuel = self.vm.fuel;
                    }
                    self.vm.stack.truncate(len - 1);
                    self.vm.stack[len - 2] = val;
                }
                Op::DefinePropIC(ic, flags) => {
                    let val = self.vm.stack.pop().expect("value");
                    let obj = self.vm.stack[self.vm.stack.len() - 1].as_obj().expect("literal object");
                    if !ic_define_prop_fast(&mut self.vm.heap, func_id, ic, obj, val) {
                        self.ic_define_prop_miss(func_id, ic, code.ic_atoms[ic as usize], flags, obj, val);
                    }
                }
                Op::GetLocalElem(a, b) => {
                    let obj = self.vm.stack[base + a as usize];
                    let key = self.vm.stack[base + b as usize];
                    if let Some(v) = fast_get_elem(&self.vm.heap, obj, key) {
                        self.vm.stack.push(v);
                    } else {
                        self.vm.stack.push(obj);
                        self.vm.stack.push(key);
                        sync_out!();
                        self.get_elem()?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::GetElem => {
                    let len = self.vm.stack.len();
                    let (obj, key) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    if let Some(v) = fast_get_elem(&self.vm.heap, obj, key) {
                        self.vm.stack.truncate(len - 1);
                        self.vm.stack[len - 2] = v;
                    } else {
                        sync_out!();
                        self.get_elem()?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::SetElem => {
                    let len = self.vm.stack.len();
                    let (obj, key, val) = (self.vm.stack[len - 3], self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    if fast_set_elem(self.vm, obj, key, val) {
                        self.vm.stack.truncate(len - 2);
                        self.vm.stack[len - 3] = val;
                    } else {
                        sync_out!();
                        self.set_elem()?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::AddI32(k) | Op::SubI32(k) => {
                    let top = self.vm.stack.len() - 1;
                    let a = self.vm.stack[top];
                    let b = JsValue::from_i32(k);
                    let bin = if matches!(op, Op::AddI32(_)) { Op::Add } else { Op::Sub };
                    if let Some(r) = fast_arith(bin, a, b) {
                        self.vm.stack[top] = r;
                    } else {
                        self.vm.stack.push(b);
                        sync_out!();
                        self.binary(bin)?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::AddLocal(s) | Op::SubLocal(s) => {
                    let top = self.vm.stack.len() - 1;
                    let a = self.vm.stack[top];
                    let b = self.vm.stack[base + s as usize];
                    let bin = if matches!(op, Op::AddLocal(_)) { Op::Add } else { Op::Sub };
                    if let Some(r) = fast_arith(bin, a, b) {
                        self.vm.stack[top] = r;
                    } else {
                        self.vm.stack.push(b);
                        sync_out!();
                        self.binary(bin)?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::AddLocalPop(s) => {
                    let len = self.vm.stack.len();
                    let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    if let Some(r) = fast_arith(Op::Add, a, b) {
                        self.vm.stack.truncate(len - 2);
                        self.vm.stack[base + s as usize] = r;
                    } else if let (Some(sa), Some(sb)) = (a.as_str_id(), b.as_str_id()) {
                        sync_out!();
                        let r = self.vm.concat_str_ids(sa, sb)?;
                        self.vm.stack.truncate(len - 2);
                        self.vm.stack[base + s as usize] = r;
                        fuel = self.vm.fuel;
                    } else {
                        sync_out!();
                        self.binary(Op::Add)?;
                        let r = self.vm.stack.pop().expect("add result");
                        self.vm.stack[base + s as usize] = r;
                        fuel = self.vm.fuel;
                    }
                }
                Op::Add | Op::Sub | Op::Mul | Op::Div => {
                    let len = self.vm.stack.len();
                    let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    if let Some(r) = fast_arith(op, a, b) {
                        self.vm.stack.truncate(len - 1);
                        self.vm.stack[len - 2] = r;
                    } else if op == Op::Add && a.is_string() && b.is_string() {
                        sync_out!();
                        let r = self.vm.concat_str_ids(a.as_str_id().unwrap(), b.as_str_id().unwrap())?;
                        self.vm.stack.truncate(len - 1);
                        self.vm.stack[len - 2] = r;
                        fuel = self.vm.fuel;
                    } else {
                        sync_out!();
                        self.binary(op)?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                    let len = self.vm.stack.len();
                    let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    let ints = JsValue::both_ints(a, b).or_else(|| {
                        if a.is_number() && b.is_number() {
                            Some((f64_to_int32(a.as_number().unwrap()), f64_to_int32(b.as_number().unwrap())))
                        } else {
                            None
                        }
                    });
                    if let Some((x, y)) = ints {
                        let r = match op {
                            Op::BitAnd => JsValue::from_i32(x & y),
                            Op::BitOr => JsValue::from_i32(x | y),
                            Op::BitXor => JsValue::from_i32(x ^ y),
                            Op::Shl => JsValue::from_i32(x.wrapping_shl(y as u32 & 31)),
                            Op::Shr => JsValue::from_i32(x >> (y as u32 & 31)),
                            _ => JsValue::number(((x as u32) >> (y as u32 & 31)) as f64),
                        };
                        self.vm.stack.truncate(len - 1);
                        self.vm.stack[len - 2] = r;
                    } else {
                        sync_out!();
                        self.binary(op)?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::Rem | Op::Pow => {
                    sync_out!();
                    self.binary(op)?;
                    fuel = self.vm.fuel;
                }
                Op::Neg => {
                    let top = self.vm.stack.len() - 1;
                    match self.vm.stack[top].as_int() {
                        Some(i) if i != 0 && i != i32::MIN => self.vm.stack[top] = JsValue::from_i32(-i),
                        _ => { sync_out!(); self.unary_number(op, |n| -n)?; fuel = self.vm.fuel; }
                    }
                }
                Op::Pos | Op::ToNumeric => {
                    if !self.vm.stack[self.vm.stack.len() - 1].is_number() {
                        sync_out!();
                        self.unary_number(op, |n| n)?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::Inc | Op::Dec => {
                    let top = self.vm.stack.len() - 1;
                    let d = if op == Op::Inc { 1 } else { -1 };
                    match self.vm.stack[top].as_int().and_then(|i| i.checked_add(d)) {
                        Some(r) => self.vm.stack[top] = JsValue::from_i32(r),
                        None => {
                            sync_out!();
                            let f: fn(f64) -> f64 = if op == Op::Inc { |n| n + 1.0 } else { |n| n - 1.0 };
                            self.unary_number(op, f)?;
                            fuel = self.vm.fuel;
                        }
                    }
                }
                Op::BitNot => {
                    let top = self.vm.stack.len() - 1;
                    match self.vm.stack[top].as_int() {
                        Some(i) => self.vm.stack[top] = JsValue::from_i32(!i),
                        None => { sync_out!(); self.unary_number(op, |n| !f64_to_int32(n) as f64)?; fuel = self.vm.fuel; }
                    }
                }
                Op::Not => {
                    let top = self.vm.stack.len() - 1;
                    self.vm.stack[top] = JsValue::from_bool(!self.vm.truthy(self.vm.stack[top]));
                }
                Op::StrictEq | Op::StrictNeq => {
                    let len = self.vm.stack.len();
                    let eq = self.vm.strict_equals(self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    self.vm.stack.truncate(len - 1);
                    self.vm.stack[len - 2] = JsValue::from_bool(eq == (op == Op::StrictEq));
                }
                Op::Eq | Op::Neq => {
                    let len = self.vm.stack.len();
                    let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    if let Some((x, y)) = JsValue::both_ints(a, b) {
                        self.vm.stack.truncate(len - 1);
                        self.vm.stack[len - 2] = JsValue::from_bool((x == y) == (op == Op::Eq));
                    } else {
                        sync_out!();
                        self.equality(op)?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::Lt | Op::Le | Op::Gt | Op::Ge => {
                    let len = self.vm.stack.len();
                    let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    if let Some(r) = fast_cmp(op, a, b) {
                        self.vm.stack.truncate(len - 1);
                        self.vm.stack[len - 2] = JsValue::from_bool(r);
                    } else {
                        sync_out!();
                        self.compare(op)?;
                        fuel = self.vm.fuel;
                    }
                }
                Op::Typeof => {
                    let top = self.vm.stack.len() - 1;
                    self.vm.stack[top] = self.vm.realm.typeof_names[self.vm.typeof_index(self.vm.stack[top])];
                }
                Op::LtJumpIfFalse(target) | Op::LeJumpIfFalse(target) | Op::GtJumpIfFalse(target) | Op::GeJumpIfFalse(target) => {
                    let len = self.vm.stack.len();
                    let (a, b) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    let cmp = match op {
                        Op::LtJumpIfFalse(_) => Op::Lt,
                        Op::LeJumpIfFalse(_) => Op::Le,
                        Op::GtJumpIfFalse(_) => Op::Gt,
                        _ => Op::Ge,
                    };
                    if let Some(r) = fast_cmp(cmp, a, b) {
                        self.vm.stack.truncate(len - 2);
                        if !r {
                            pc = target as usize;
                        }
                    } else {
                        sync_out!();
                        self.compare(cmp)?;
                        fuel = self.vm.fuel;
                        if !self.vm.stack.pop().unwrap().as_bool().unwrap_or(false) {
                            pc = target as usize;
                        }
                    }
                }
                Op::StrictEqJumpIfFalse(target) | Op::StrictNeqJumpIfFalse(target) => {
                    let len = self.vm.stack.len();
                    let eq = self.vm.strict_equals(self.vm.stack[len - 2], self.vm.stack[len - 1]);
                    self.vm.stack.truncate(len - 2);
                    if eq != matches!(op, Op::StrictEqJumpIfFalse(_)) {
                        pc = target as usize;
                    }
                }
                Op::Jump(target) => pc = target as usize,
                Op::JumpBack(target) => {
                    check_fuel!();
                    pc = target as usize;
                    enter_native!(true);
                }
                Op::JumpIfNullish(target) | Op::JumpIfNotNullish(target) => {
                    if self.vm.stack.pop().unwrap().is_nullish() == matches!(op, Op::JumpIfNullish(_)) {
                        pc = target as usize;
                    }
                }
                Op::JumpIfNotUndefined(target) => {
                    if !self.vm.stack.pop().unwrap().is_undefined() {
                        pc = target as usize;
                    }
                }
                Op::JumpIfFalse(target) | Op::JumpIfTrue(target) => {
                    let v = self.vm.stack.pop().expect("condition");
                    let truthy = v.as_bool().unwrap_or_else(|| self.vm.truthy(v));
                    if truthy == matches!(op, Op::JumpIfTrue(_)) {
                        pc = target as usize;
                    }
                }
                Op::PushCatch(handler_pc) | Op::PushFinally(handler_pc) => {
                    let stack_len = self.vm.stack.len() as u32;
                    self.vm.try_stack.push(TryEntry {
                        handler_pc,
                        stack_len,
                        is_finally: matches!(op, Op::PushFinally(_)),
                    });
                }
                Op::PopTry => {
                    if self.vm.try_stack.len() > self.vm.frames[fi].try_base as usize {
                        self.vm.try_stack.pop();
                    }
                }
                Op::MakeClosure(func) => {
                    let v = self.make_closure(func);
                    self.vm.stack.push(v);
                }
                Op::Call(argc) => {
                    if let Some((new_fi, callee_func, new_base)) = try_inline_js_call(self.vm, fi, pc, func_id, &code, argc as usize) {
                        fi = new_fi;
                        if callee_func != func_id { func_id = callee_func; code = Rc::clone(self.vm.heap.func(func_id)); }
                        base = new_base;
                        pc = 0;
                    } else {
                        sync_out!();
                        if self.call_op(argc as usize, false)? { reload_frame!(); } else { fuel = self.vm.fuel; }
                    }
                    enter_native!(false);
                }
                Op::TailCall(argc) => { sync_out!(); self.tail_call_op(argc as usize)?; reload_frame!(); enter_native!(false); }
                Op::Construct(argc) => {
                    sync_out!();
                    if self.call_op(argc as usize, true)? { reload_frame!(); enter_native!(false); } else { fuel = self.vm.fuel; }
                }
                Op::Return => {
                    let result = self.vm.stack.pop().expect("return value");
                    finish_return!(result);
                }
                Op::CheckFuel => check_fuel!(),
                other => {
                    sync_out!();
                    if let Some(done) = self.exec_cold_op(other, &code, fi, base, entry)? { return Ok(done); }
                    reload_frame!();
                    enter_native!(false);
                }
            }
            if SINGLE {
                sync_out!();
                return Ok(JsValue::UNDEFINED);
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
        let this_val = code.this_slot().map_or(frame.this_val, |i| vm.stack[base + i as usize]);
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
        self.vm.stack.push(result);
        Ok(None)
    }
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
        ObjectKind::TypedArray { kind, buffer, byte_offset, len }
            if idx < len as usize && !kind.is_bigint() && heap.buffer_flags == 0 =>
        {
            let data = heap.obj(buffer).kind.attached_bytes()?;
            // Index fixed-width elements in the projected byte slice. The single
            // element bounds check covers every byte, including views with an offset.
            let bytes = data.get(byte_offset as usize..)?;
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
            let arr = vm.heap.arrays.get_live_mut(a.0);
            if let Some(slot) = arr.elements.get_mut(idx).filter(|s| !s.is_hole()) {
                *slot = val;
                return true;
            }
            if idx == arr.elements.len() && idx == arr.len as usize && arr.length_writable && arr.len < u32::MAX && vm.dense_append_ok(o) {
                let arr = vm.heap.arrays.get_live_mut(a.0);
                arr.elements.push(val);
                arr.len += 1;
                vm.heap.note_alloc(8);
                return true;
            }
            return false;
        }
        ObjectKind::TypedArray { kind, buffer, byte_offset, len }
            if idx < len as usize && val.is_number() && !kind.is_bigint() && kind != TypedArrayKind::Float16 =>
        {
            (kind, buffer, byte_offset as usize)
        }
        _ => return false,
    };
    if vm.heap.buffer_flags != 0 {
        return false;
    }
    let (kind, buffer, byte_offset) = typed;
    let Some(data) = vm.heap.obj_mut(buffer).kind.attached_bytes_mut() else { return false };
    let Some(bytes) = data.get_mut(byte_offset..) else { return false };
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
fn fast_arith(op: Op, a: JsValue, b: JsValue) -> Option<JsValue> {
    if let Some((x, y)) = JsValue::both_ints(a, b) {
        return match op {
            Op::Add => Some(x.checked_add(y).map_or_else(|| JsValue::from_f64(x as f64 + y as f64), JsValue::from_i32)),
            Op::Sub => Some(x.checked_sub(y).map_or_else(|| JsValue::from_f64(x as f64 - y as f64), JsValue::from_i32)),
            Op::Mul => match x.checked_mul(y) {
                Some(r) if r != 0 || (x >= 0 && y >= 0) => Some(JsValue::from_i32(r)),
                _ => Some(JsValue::number(x as f64 * y as f64)),
            },
            _ => Some(JsValue::number(x as f64 / y as f64)),
        };
    }
    if a.is_number() && b.is_number() {
        let (x, y) = (a.as_number().unwrap(), b.as_number().unwrap());
        return Some(JsValue::number(match op {
            Op::Add => x + y,
            Op::Sub => x - y,
            Op::Mul => x * y,
            _ => x / y,
        }));
    }
    None
}

#[inline(always)]
fn fast_cmp(op: Op, a: JsValue, b: JsValue) -> Option<bool> {
    if let Some((x, y)) = JsValue::both_ints(a, b) {
        return Some(match op {
            Op::Lt => x < y,
            Op::Le => x <= y,
            Op::Gt => x > y,
            _ => x >= y,
        });
    }
    if a.is_number() && b.is_number() {
        let (x, y) = (a.as_number().unwrap(), b.as_number().unwrap());
        return Some(match op {
            Op::Lt => x < y,
            Op::Le => x <= y,
            Op::Gt => x > y,
            _ => x >= y,
        });
    }
    None
}

#[inline(always)]
fn try_inline_js_call(
    vm: &mut Vm,
    fi: usize,
    pc: usize,
    cur_func: FuncId,
    cur_code: &FunctionBytecode,
    argc: usize,
) -> Option<(usize, FuncId, usize)> {
    if !vm.realms.is_empty() || vm.frames.len() >= vm.budget.max_call_depth {
        return None;
    }
    let func_slot = vm.stack.len() - argc - 2;
    let oid = vm.stack[func_slot].as_obj()?;
    let ObjectKind::Closure { func: callee_func, .. } = vm.heap.obj(oid).kind else { return None };
    let c = if callee_func == cur_func { cur_code } else { vm.heap.func(callee_func) };
    // A stub (no code yet) is compiled on the general call path.
    if c.ops.is_empty() || c.is_async() || c.is_generator() || matches!(c.kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor) {
        return None;
    }
    let (strict, is_arrow, fn_kind, uses_args, param_count, local_count) =
        (c.strict(), c.is_arrow(), c.kind, c.uses_arguments(), c.param_count, c.local_count);
    let raw_this = vm.stack[func_slot + 1];
    let this_val = if strict || is_arrow || raw_this.is_object() {
        raw_this
    } else if raw_this.is_nullish() {
        JsValue::from_obj(vm.global)
    } else {
        return None;
    };
    vm.frames[fi].pc = pc as u32;
    let new_base = func_slot + 2;
    let keep_args = uses_args || (!strict && fn_kind == FuncKind::Normal && !is_arrow);
    let (args_start, args_len) = if keep_args {
        let s = vm.saved_args.len() as u32;
        vm.saved_args.extend_from_slice(&vm.stack[new_base..]);
        (s, argc as u32)
    } else {
        (u32::MAX, 0)
    };
    vm.stack.resize(new_base + param_count as usize, JsValue::UNDEFINED);
    vm.stack.resize(new_base + (local_count as usize).max(param_count as usize), JsValue::UNDEFINED);
    let try_base = vm.try_stack.len() as u32;
    vm.heap.ensure_ic_table(callee_func);
    vm.frames.push(CallFrame {
        kind: FrameKind::Normal,
        func: callee_func,
        closure: oid,
        caller_realm: vm.current_realm,
        is_construct: false,
        pc: 0,
        base: new_base as u32,
        try_base,
        args_start,
        args_len,
        this_val,
        new_target: JsValue::UNDEFINED,
    });
    Some((vm.frames.len() - 1, callee_func, new_base))
}
