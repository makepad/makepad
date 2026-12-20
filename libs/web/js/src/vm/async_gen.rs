//! Suspension saves the frame's registers and closes live upvalues; the
//! function's static handler table needs no rebasing. Resumption restores
//! the current values of captured bindings, including writes by escaped
//! closures, and delivers the resumption value to the register the
//! suspending instruction named.
use super::*;
use crate::builtins::iterator::result;
use crate::reg_bytecode::{find_handler, suspend, NO_REG};
use crate::gc::GcTracer;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeneratorState {
    SuspendedStart,
    SuspendedYield,
    Executing,
    AwaitingReturn,
    Completed,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GenResumeKind {
    Next,
    Return,
    Throw,
}
use GenResumeKind::*;
use GeneratorState::*;

#[derive(Clone, Copy)]
struct AsyncGenRequest {
    kind: GenResumeKind,
    arg: JsValue,
    promise: ObjId,
}

pub struct SuspendedFrame {
    func: FuncId,
    closure: ObjId,
    pc: u32,
    this_val: JsValue,
    new_target: JsValue,
    /// The frame's registers.
    stack: Vec<JsValue>,
    /// The register that receives the resumption value.
    ret_reg: u16,
    args: Option<Vec<JsValue>>,
    captured_slots: Vec<(usize, UpvalueId)>,
}
impl SuspendedFrame {
    pub(crate) fn bytes(&self) -> usize {
        self.stack.len() * 8
            + self.args.as_ref().map_or(0, |a| 8 * a.len())
            + self.captured_slots.len() * std::mem::size_of::<(usize, UpvalueId)>()
    }
    pub(crate) fn trace(&self, t: &mut GcTracer) {
        t.mark_func(self.func);
        t.mark_obj(self.closure);
        t.mark_value(self.this_val);
        t.mark_value(self.new_target);
        for v in self.stack.iter().chain(self.args.iter().flatten()) {
            t.mark_value(*v);
        }
        for (_, u) in &self.captured_slots {
            t.mark_upvalue(*u);
        }
    }
}
pub struct GeneratorData {
    state: GeneratorState,
    is_async: bool,
    frame: Option<SuspendedFrame>,
    async_queue: VecDeque<AsyncGenRequest>,
    draining: bool,
}
impl GeneratorData {
    pub(crate) fn bytes(&self) -> usize {
        self.frame.as_ref().map_or(0, |f| f.bytes()) + self.async_queue.len() * std::mem::size_of::<AsyncGenRequest>()
    }
    pub(crate) fn trace(&self, t: &mut GcTracer) {
        if let Some(f) = &self.frame {
            f.trace(t);
        }
        for r in &self.async_queue {
            t.mark_value(r.arg);
            t.mark_obj(r.promise);
        }
    }
}

impl Vm {
    fn generator(&mut self, id: ObjId) -> &mut GeneratorData {
        match &mut self.heap.obj_mut(id).kind {
            ObjectKind::Generator(g) => g,
            _ => unreachable!(),
        }
    }
    fn suspend_frame(&mut self) -> JsResult<SuspendedFrame> {
        let base = self.frames.last().unwrap().base as usize;
        self.check_alloc((self.stack.len() - base).saturating_mul(8))?;
        let f = self.frames.pop().unwrap();
        self.switch_realm(f.caller_realm);
        let mut captured_slots = Vec::new();
        while let Some(&(slot, id)) = self.open_upvalues.last() {
            if slot < base {
                break;
            }
            self.open_upvalues.pop();
            self.heap.set_upvalue(id, Upvalue::Closed(self.stack[slot]));
            captured_slots.push((slot - base, id));
        }
        captured_slots.reverse();
        let args = if f.args_start != u32::MAX {
            let saved = self.saved_args.split_off(f.args_start as usize);
            debug_assert_eq!(saved.len(), f.args_len as usize);
            Some(saved)
        } else {
            None
        };
        let sf = SuspendedFrame {
            func: f.func,
            closure: f.closure,
            pc: f.pc,
            this_val: self.stack[base - 1],
            new_target: f.new_target,
            stack: self.stack.split_off(base),
            ret_reg: f.ret_reg,
            args,
            captured_slots,
        };
        self.stack.truncate(base - 2);
        self.heap.note_alloc(sf.bytes());
        Ok(sf)
    }
    fn restore_frame(&mut self, sf: SuspendedFrame, kind: FrameKind) -> JsResult<()> {
        if self.frames.len() >= self.budget.max_call_depth {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.stack.extend([JsValue::from_obj(sf.closure), sf.this_val]);
        let base = self.stack.len();
        self.stack.extend(sf.stack);
        for (rel, id) in sf.captured_slots {
            let Upvalue::Closed(v) = self.heap.upvalue(id) else { unreachable!() };
            self.stack[base + rel] = v;
            self.heap.set_upvalue(id, Upvalue::Open(base + rel));
            self.open_upvalues.push((base + rel, id));
        }
        let (args_start, args_len) = match sf.args {
            Some(a) => {
                let s = self.saved_args.len() as u32;
                let l = a.len() as u32;
                self.saved_args.extend(a);
                (s, l)
            }
            None => (u32::MAX, 0),
        };
        let caller_realm = self.current_realm;
        let callee_realm = self.fn_realm(sf.closure);
        self.switch_realm(callee_realm);
        self.heap.ensure_ic_table(sf.func);
        self.frames.push(CallFrame {
            kind,
            func: sf.func,
            closure: sf.closure,
            caller_realm,
            is_construct: false,
            native_retired: false,
            pc: sf.pc,
            base: base as u32,
            frame_size: (self.stack.len() - base) as u16,
            ret_reg: sf.ret_reg,
            args_start,
            args_len,
            new_target: sf.new_target,
        });
        Ok(())
    }
}

impl JsContext<'_> {
    fn attach_resume(&mut self, p: ObjId, target: ObjId) {
        let yes = self.vm.helper(ObjectKind::AsyncResume { target, is_reject: false }, 1);
        let no = self.vm.helper(ObjectKind::AsyncResume { target, is_reject: true }, 1);
        self.await_handlers(p, yes, Some(no));
    }
    /// Suspends the running frame (`suspend::*` `sub`) with `value`; the
    /// frame's `ret_reg` names the register its resumption value goes to.
    /// Returns what the frame's caller receives.
    pub(super) fn suspend_op(&mut self, sub: u8, value: JsValue) -> JsResult<JsValue> {
        self.with_temp_roots(|cx| cx.do_suspend(sub, value))
    }
    fn do_suspend(&mut self, sub: u8, value: JsValue) -> JsResult<JsValue> {
        let frame = self.vm.frames.last().unwrap();
        let kind = frame.kind;
        if sub == suspend::START {
            let is_async = self.vm.heap.func(frame.func).is_async();
            let f = JsValue::from_obj(frame.closure);
            let default = if is_async { self.vm.realm.async_gen_proto } else { self.vm.realm.gen_proto };
            let proto = self.prototype_for_new(f, default)?;
            let sf = self.vm.suspend_frame()?;
            return Ok(JsValue::from_obj(self.vm.alloc_object(
                Some(proto),
                ObjectKind::Generator(Box::new(GeneratorData {
                    state: SuspendedStart,
                    is_async,
                    frame: Some(sf),
                    async_queue: VecDeque::new(),
                    draining: false,
                })),
            )));
        }
        self.root(value);
        let awaited = if sub == suspend::AWAIT {
            let p = self.promise_for_await(value)?;
            self.root(JsValue::from_obj(p));
            Some(p)
        } else {
            None
        };
        let sf = self.vm.suspend_frame()?;
        match kind {
            FrameKind::Async { promise, caller_waiting } => {
                let target = self.vm.alloc_object(None, ObjectKind::AsyncContext { promise, frame: Some(Box::new(sf)) });
                self.attach_resume(awaited.unwrap(), target);
                Ok(if caller_waiting { JsValue::from_obj(promise) } else { JsValue::UNDEFINED })
            }
            FrameKind::Generator(g) | FrameKind::AsyncGenerator(g) => {
                self.root(JsValue::from_obj(g));
                self.vm.generator(g).frame = Some(sf);
                if let Some(p) = awaited {
                    self.attach_resume(p, g);
                    return Ok(JsValue::UNDEFINED);
                }
                self.vm.generator(g).state = SuspendedYield;
                let item = if sub == suspend::YIELD_DELEGATE { value } else { result(self.vm, value, false) };
                if matches!(kind, FrameKind::AsyncGenerator(_)) {
                    self.complete_request(g, Ok(item))?;
                    Ok(JsValue::UNDEFINED)
                } else {
                    Ok(item)
                }
            }
            FrameKind::Normal => unreachable!(),
        }
    }

    fn resolve_async_result(&mut self, promise: ObjId, value: JsValue) -> JsResult<()> {
        self.with_temp_roots(|cx| {
            cx.root(value);
            cx.root(JsValue::from_obj(promise));
            cx.resolve_promise(promise, value)
        })
    }

    fn complete_request(&mut self, g: ObjId, r: Result<JsValue, JsValue>) -> JsResult<()> {
        let req = self.vm.generator(g).async_queue.pop_front().unwrap();
        match r {
            Ok(v) => self.resolve_async_result(req.promise, v),
            Err(e) => {
                self.vm.settle(req.promise, Err(e));
                Ok(())
            }
        }
    }

    pub(super) fn finish_frame(&mut self, kind: FrameKind, v: JsValue) -> JsResult<JsValue> {
        match kind {
            FrameKind::Normal => Ok(v),
            FrameKind::Generator(g) => {
                self.vm.generator(g).state = Completed;
                Ok(result(self.vm, v, true))
            }
            FrameKind::Async { promise, caller_waiting } => {
                self.resolve_async_result(promise, v)?;
                Ok(if caller_waiting { JsValue::from_obj(promise) } else { JsValue::UNDEFINED })
            }
            FrameKind::AsyncGenerator(g) => {
                self.vm.generator(g).state = Completed;
                let item = result(self.vm, v, true);
                self.complete_request(g, Ok(item))?;
                Ok(JsValue::UNDEFINED)
            }
        }
    }
    pub(super) fn frame_exception(&mut self, kind: FrameKind, e: JsException) -> JsResult<Option<JsValue>> {
        let thrown = match e {
            JsException::Thrown(v) => Some(v),
            JsException::BudgetExceeded => None,
        };
        match kind {
            FrameKind::Normal => {}
            FrameKind::Generator(g) => self.vm.generator(g).state = Completed,
            FrameKind::AsyncGenerator(g) => {
                self.vm.generator(g).state = Completed;
                if let Some(v) = thrown {
                    self.complete_request(g, Err(v))?;
                    return Ok(Some(JsValue::UNDEFINED));
                }
            }
            FrameKind::Async { promise, caller_waiting } => {
                if let Some(v) = thrown {
                    self.vm.settle(promise, Err(v));
                    return Ok(Some(if caller_waiting { JsValue::from_obj(promise) } else { JsValue::UNDEFINED }));
                }
            }
        }
        Ok(None)
    }

    fn run_resume(&mut self, entry: usize, kind: GenResumeKind, v: JsValue, start: bool) -> JsResult<JsValue> {
        if !start {
            match kind {
                Next => self.vm.deliver(v),
                Throw => {
                    if let Some(done) = self.unwind(JsException::Thrown(v), entry)? {
                        return Ok(done);
                    }
                }
                Return => {
                    // The innermost `finally` around the suspension point
                    // runs with a return completion.
                    let f = self.vm.frames.last().unwrap();
                    let code = self.vm.heap.func(f.func);
                    if let Some(h) = find_handler(code.handlers(), f.pc - 1, true) {
                        let base = f.base as usize;
                        self.vm.frames.last_mut().unwrap().pc = h.handler_pc;
                        self.vm.stack[base + h.val_reg as usize] = v;
                        debug_assert!(h.kind_reg != NO_REG);
                        self.vm.stack[base + h.kind_reg as usize] = JsValue::from_i32(2);
                    } else {
                        let f = self.vm.frames.pop().unwrap();
                        if f.args_start != u32::MAX {
                            self.vm.saved_args.truncate(f.args_start as usize);
                        }
                        self.vm.close_upvalues(f.base as usize);
                        self.vm.stack.truncate(f.base as usize - 2);
                        let res = self.finish_frame(f.kind, v);
                        self.vm.switch_realm(f.caller_realm);
                        return res;
                    }
                }
            }
        }
        self.run(entry)
    }
    fn resume_generator_frame(&mut self, g: ObjId, k: GenResumeKind, v: JsValue, start: bool) -> JsResult<JsValue> {
        if self.vm.frames.len() >= self.vm.budget.max_call_depth {
            return Err(self.vm.range_error("Maximum call stack size exceeded"));
        }
        let data = self.vm.generator(g);
        data.state = Executing;
        let kind = if data.is_async { FrameKind::AsyncGenerator(g) } else { FrameKind::Generator(g) };
        let frame = data.frame.take().unwrap();
        let entry = self.vm.frames.len();
        self.vm.restore_frame(frame, kind)?;
        self.run_resume(entry, k, v, start)
    }
    pub(crate) fn generator_request(
        &mut self,
        t: JsValue,
        k: GenResumeKind,
        v: JsValue,
        asynchronous: bool,
    ) -> JsResult<JsValue> {
        let promise = if asynchronous {
            let p = self.vm.pending_promise(self.vm.realm.promise_proto);
            self.root(JsValue::from_obj(p));
            Some(p)
        } else {
            None
        };
        let Some(g) = t
            .as_obj()
            .filter(|o| matches!(&self.vm.heap.obj(*o).kind,ObjectKind::Generator(d) if d.is_async==asynchronous))
        else {
            let e = self.vm.type_error("Incompatible generator receiver");
            if let (Some(p), JsException::Thrown(v)) = (promise, e) {
                self.vm.settle(p, Err(v));
                return Ok(JsValue::from_obj(p));
            }
            return Err(e);
        };
        if let Some(p) = promise {
            self.vm.heap.note_alloc(std::mem::size_of::<AsyncGenRequest>());
            self.vm.generator(g).async_queue.push_back(AsyncGenRequest { kind: k, arg: v, promise: p });
            self.drain_generator(g)?;
            return Ok(JsValue::from_obj(p));
        }
        let d = self.vm.generator(g);
        let start = d.state == SuspendedStart;
        match d.state {
            Executing => Err(self.vm.type_error("Generator is already running")),
            Completed | SuspendedStart if d.state == Completed || k != Next => {
                d.frame = None;
                d.state = Completed;
                match k {
                    Throw => Err(JsException::Thrown(v)),
                    _ => Ok(result(self.vm, if k == Next { JsValue::UNDEFINED } else { v }, true)),
                }
            }
            _ => self.resume_generator_frame(g, k, v, start),
        }
    }
    fn drain_generator(&mut self, g: ObjId) -> JsResult<()> {
        if self.vm.generator(g).draining {
            return Ok(());
        }
        self.vm.generator(g).draining = true;
        let r = (|| {
            loop {
                let d = self.vm.generator(g);
                let Some(req) = d.async_queue.front().copied() else { break };
                let state = d.state;
                if matches!(state, Executing | AwaitingReturn) {
                    break;
                }
                self.vm.tick()?;
                if req.kind == Return {
                    if state != SuspendedYield {
                        self.vm.generator(g).frame = None;
                    }
                    self.vm.generator(g).state = AwaitingReturn;
                    match self.promise_for_await(req.arg) {
                        Ok(p) => self.attach_resume(p, g),
                        Err(JsException::Thrown(e)) => {
                            self.await_return(g, Err(e))?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                    break;
                }
                if state == Completed || (state == SuspendedStart && req.kind == Throw) {
                    self.vm.generator(g).frame = None;
                    self.vm.generator(g).state = Completed;
                    let r =
                        if req.kind == Throw { Err(req.arg) } else { Ok(result(self.vm, JsValue::UNDEFINED, true)) };
                    self.complete_request(g, r)?;
                } else {
                    self.resume_generator_frame(g, req.kind, req.arg, state == SuspendedStart)?;
                }
            }
            Ok(())
        })();
        self.vm.generator(g).draining = false;
        r
    }
    fn await_return(&mut self, g: ObjId, r: Result<JsValue, JsValue>) -> JsResult<()> {
        if self.vm.generator(g).frame.is_some() {
            let (k, v) = match r {
                Ok(v) => (Return, v),
                Err(e) => (Throw, e),
            };
            self.resume_generator_frame(g, k, v, false)?;
        } else {
            self.vm.generator(g).state = Completed;
            let r = r.map(|v| result(self.vm, v, true));
            self.complete_request(g, r)?;
        }
        Ok(())
    }
}

pub(crate) fn resume_job(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ObjectKind::AsyncResume { target, is_reject } = cx.vm.heap.obj(t.as_obj().unwrap()).kind else {
        unreachable!()
    };
    let v = crate::builtins::arg(args, 0);
    let k = if is_reject { Throw } else { Next };
    match &mut cx.vm.heap.obj_mut(target).kind {
        ObjectKind::AsyncContext { promise, frame } => {
            let Some(frame) = frame.take() else { return Ok(JsValue::UNDEFINED) };
            let kind = FrameKind::Async { promise: *promise, caller_waiting: false };
            let entry = cx.vm.frames.len();
            cx.vm.restore_frame(*frame, kind)?;
            cx.run_resume(entry, k, v, false)?;
        }
        ObjectKind::Generator(d) => {
            if d.state == AwaitingReturn {
                cx.await_return(target, if is_reject { Err(v) } else { Ok(v) })?;
            } else {
                cx.resume_generator_frame(target, k, v, false)?;
            }
            cx.drain_generator(target)?;
        }
        _ => unreachable!(),
    }
    Ok(JsValue::UNDEFINED)
}
