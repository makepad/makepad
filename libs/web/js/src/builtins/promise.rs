//! Promise capabilities, reactions, and the realm's FIFO job queue.
use super::{arg, constructor, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsException, JsResult};
use crate::gc::GcTracer;
use crate::object::{ObjectKind, PromiseAllElemData, PropFlags, SlotValue};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::cell::Cell;
use std::rc::Rc;

#[derive(Clone, Copy)]
struct Capability {
    promise: ObjId,
    resolve: ObjId,
    reject: ObjId,
}
#[derive(Clone, Copy)]
struct Reaction {
    yes: Option<ObjId>,
    no: Option<ObjId>,
    next: Capability,
}
#[derive(Default, PartialEq, Eq)]
enum RejectionReport {
    #[default]
    Pending,
    Notifying,
    Reported,
}

#[derive(Default)]
pub struct PromiseData {
    result: Option<Result<JsValue, JsValue>>,
    reactions: Vec<Reaction>,
    /// `[[PromiseIsHandled]]`: a reaction was ever attached.
    handled: bool,
    report: RejectionReport,
    realm: crate::RealmId,
    incarnation: u64,
}
impl PromiseData {
    pub(crate) fn trace(&self, t: &mut GcTracer) {
        if let Some(Ok(v) | Err(v)) = self.result {
            t.mark_value(v);
        }
        for r in &self.reactions {
            for o in [r.yes, r.no].into_iter().flatten() {
                t.mark_obj(o);
            }
            for o in [r.next.promise, r.next.resolve, r.next.reject] {
                t.mark_obj(o);
            }
        }
    }
    pub(crate) fn reaction_bytes(&self) -> usize {
        self.reactions.len() * std::mem::size_of::<Reaction>()
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PromiseElemMode {
    AllFulfill,
    AllSettledFulfill,
    AllSettledReject,
    AnyReject,
}

pub(crate) struct Microtask {
    func: ObjId,
    this_val: JsValue,
    args: Vec<JsValue>,
    resolve: Option<ObjId>,
    reject: Option<ObjId>,
}
impl Microtask {
    pub(crate) fn trace(&self, t: &mut GcTracer) {
        t.mark_value(self.this_val);
        t.mark_obj(self.func);
        for o in [self.resolve, self.reject].into_iter().flatten() {
            t.mark_obj(o)
        }
        for v in &self.args {
            t.mark_value(*v);
        }
    }
    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + 8 * self.args.len()
    }
    /// The `this` of a plain call of `func`.
    pub(crate) fn receiver_of(&self, func: ObjId) -> Option<JsValue> {
        (self.func == func).then_some(self.this_val)
    }
}
impl Vm {
    pub(crate) fn pending_promise(&mut self, proto: ObjId) -> ObjId {
        let data = PromiseData { realm: self.current_realm(), incarnation: self.current_realm_incarnation(), ..Default::default() };
        self.alloc_object(Some(proto), ObjectKind::Promise(Box::new(data)))
    }
    pub(crate) fn create_promise(&mut self) -> (ObjId, ObjId, ObjId) {
        let promise = self.pending_promise(self.realm.promise_proto);
        let (resolve, reject) = self.resolving_functions(promise);
        (promise, resolve, reject)
    }
    pub(crate) fn helper(&mut self, kind: ObjectKind, length: i32) -> ObjId {
        let o = self.alloc_object(Some(self.realm.function_proto), kind);
        let empty = self.new_string("");
        let fn_shape = self.realm.fn_shape;
        self.heap.obj_mut(o).init_inline_2(fn_shape, JsValue::from_i32(length), empty);
        o
    }
    pub(crate) fn resolving_functions(&mut self, promise: ObjId) -> (ObjId, ObjId) {
        let resolved = Rc::new(Cell::new(false));
        (
            self.helper(ObjectKind::PromiseResolver { promise, is_reject: false, resolved: resolved.clone() }, 1),
            self.helper(ObjectKind::PromiseResolver { promise, is_reject: true, resolved }, 1),
        )
    }
    fn enqueue(
        &mut self,
        func: ObjId,
        this_val: JsValue,
        args: Vec<JsValue>,
        resolve: Option<ObjId>,
        reject: Option<ObjId>,
    ) {
        let job = Microtask { func, this_val, args, resolve, reject };
        self.heap.note_alloc(job.bytes());
        self.microtasks.push_back(job);
    }
    pub(crate) fn enqueue_call(&mut self, func: ObjId, this_val: JsValue, args: Vec<JsValue>) {
        self.enqueue(func, this_val, args, None, None)
    }
}

impl Vm {
    /// HostPromiseRejectionTracker: drains the rejections no handler saw
    /// (marking them reported) and those handled after their report.
    pub(crate) fn take_promise_rejections(&mut self, defer: bool) -> (Vec<(ObjId, JsValue)>, Vec<(ObjId, JsValue)>) {
        let mut unhandled = std::mem::take(&mut self.unhandled_rejections);
        self.stale_rejections = 0;
        unhandled.retain(|&(o, _)| {
            let ObjectKind::Promise(d) = &mut self.heap.obj_mut(o).kind else { return false };
            if d.handled {
                return false;
            }
            d.report = if defer { RejectionReport::Notifying } else { RejectionReport::Reported };
            true
        });
        (unhandled, self.take_handled_rejections())
    }

    /// Handlers attached after notification queue a task immediately.
    pub fn take_handled_rejections(&mut self) -> Vec<(ObjId, JsValue)> {
        std::mem::take(&mut self.handled_rejections)
    }

    /// The realm of a promise and whether it acquired a handler before delivery.
    pub fn promise_notification(&self, promise: ObjId) -> Option<(crate::RealmId, bool)> {
        let ObjectKind::Promise(d) = &self.heap.obj(promise).kind else { return None };
        (self.realm_incarnation(d.realm) == Some(d.incarnation)).then_some((d.realm, d.handled))
    }

    /// HTML adds only still-unhandled promises to the outstanding set.
    pub fn finish_rejection_report(&mut self, promise: ObjId) {
        if let ObjectKind::Promise(d) = &mut self.heap.obj_mut(promise).kind {
            if !d.handled { d.report = RejectionReport::Reported; }
        }
    }
    /// The queued rejection of `o` got a handler. The last one queued goes at
    /// once, and the others together when they are half the list: O(1) each.
    fn forget_rejection(&mut self, o: ObjId) {
        if self.unhandled_rejections.last().is_some_and(|&(p, _)| p == o) {
            self.unhandled_rejections.pop();
            return;
        }
        self.stale_rejections += 1;
        if self.stale_rejections * 2 > self.unhandled_rejections.len() {
            let heap = &self.heap;
            self.unhandled_rejections.retain(|&(p, _)| !matches!(&heap.obj(p).kind, ObjectKind::Promise(d) if d.handled));
            self.stale_rejections = 0;
        }
    }
    fn react(&mut self, r: Reaction, result: Result<JsValue, JsValue>) {
        let (handler, next, v) = match result {
            Ok(v) => (r.yes, r.next.resolve, v),
            Err(v) => (r.no, r.next.reject, v),
        };
        if let Some(f) = handler {
            self.enqueue(f, JsValue::UNDEFINED, vec![v], Some(r.next.resolve), Some(r.next.reject));
        } else {
            self.enqueue_call(next, JsValue::UNDEFINED, vec![v]);
        }
    }
    pub(crate) fn settle(&mut self, o: ObjId, result: Result<JsValue, JsValue>) {
        let ObjectKind::Promise(d) = &mut self.heap.obj_mut(o).kind else { unreachable!() };
        if d.result.is_some() {
            return;
        }
        d.result = Some(result);
        if let Err(v) = result {
            if !d.handled {
                self.unhandled_rejections.push((o, v));
                self.heap.note_alloc(std::mem::size_of::<(ObjId, JsValue)>());
            }
        }
        let ObjectKind::Promise(d) = &mut self.heap.obj_mut(o).kind else { unreachable!() };
        for r in std::mem::take(&mut d.reactions) {
            self.react(r, result);
        }
    }
    fn observe(&mut self, o: ObjId, r: Reaction) {
        let ObjectKind::Promise(d) = &mut self.heap.obj_mut(o).kind else { unreachable!() };
        let first = !std::mem::replace(&mut d.handled, true);
        let Some(result) = d.result else {
            d.reactions.push(r);
            self.heap.note_alloc(std::mem::size_of::<Reaction>());
            return;
        };
        if let (true, Err(v)) = (first, result) {
            if d.report == RejectionReport::Reported {
                self.handled_rejections.push((o, v));
                self.heap.note_alloc(std::mem::size_of::<(ObjId, JsValue)>());
            } else if d.report == RejectionReport::Pending {
                self.forget_rejection(o);
            }
        }
        self.react(r, result);
    }
}
impl JsContext<'_> {
    pub(crate) fn drain_jobs(&mut self) -> JsResult<usize> {
        self.drain_jobs_bounded(usize::MAX, |_, e| Err(JsException::Thrown(e)))
    }

    /// Whether the JavaScript execution context stack is empty: no script
    /// frame is running. A native function sees `true` when the host called it
    /// with no script below, and `false` when script did.
    pub fn is_script_stack_empty(&self) -> bool {
        self.vm.frames.is_empty()
    }

    /// HTML "perform a microtask checkpoint", for a host that has called back
    /// into script and is about to do so again, as between two event listeners
    /// ("clean up after running script"). Returns the number of jobs run, which
    /// is zero while script is on the stack or a checkpoint is already running.
    ///
    /// Jobs run script and may collect garbage: values the caller holds across
    /// this must be rooted. `max_jobs` and `on_throw` are as for
    /// [`crate::JsRuntime::run_microtasks_bounded`].
    pub fn microtask_checkpoint(
        &mut self,
        max_jobs: usize,
        on_throw: impl FnMut(&mut JsContext<'_>, JsValue) -> JsResult<()>,
    ) -> JsResult<usize> {
        Ok(self.run_microtask_checkpoint(max_jobs, on_throw)?.unwrap_or(0))
    }

    /// Like [`Self::microtask_checkpoint`], distinguishing a suppressed checkpoint
    /// (`None`) from an empty one (`Some(0)`) for host cleanup steps.
    pub fn run_microtask_checkpoint(
        &mut self,
        max_jobs: usize,
        on_throw: impl FnMut(&mut JsContext<'_>, JsValue) -> JsResult<()>,
    ) -> JsResult<Option<usize>> {
        if !self.is_script_stack_empty() || self.vm.draining_jobs {
            return Ok(None);
        }
        self.drain_jobs_bounded(max_jobs, on_throw).map(Some)
    }

    pub(crate) fn drain_jobs_bounded(
        &mut self,
        max_jobs: usize,
        on_throw: impl FnMut(&mut JsContext<'_>, JsValue) -> JsResult<()>,
    ) -> JsResult<usize> {
        // Safepoints read the clock now and then; a host that runs checkpoint after checkpoint
        // on what is left of one time budget is held to it here.
        if self.vm.run_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(self.vm.budget_exceeded(crate::error::BudgetLimit::RunTime));
        }
        let outer = std::mem::replace(&mut self.vm.draining_jobs, true);
        let result = self.run_jobs(max_jobs, on_throw);
        self.vm.draining_jobs = outer;
        result
    }

    fn run_jobs(
        &mut self,
        max_jobs: usize,
        mut on_throw: impl FnMut(&mut JsContext<'_>, JsValue) -> JsResult<()>,
    ) -> JsResult<usize> {
        let mut count = 0;
        while !self.vm.microtasks.is_empty() {
            if count >= max_jobs {
                return Err(self.vm.budget_exceeded(crate::error::BudgetLimit::Microtasks));
            }
            self.vm.tick()?;
            self.safepoint()?;
            let job = self.vm.microtasks.pop_front().unwrap();
            self.vm.kept_alive.clear();
            let mark = self.root_mark();
            for o in [job.resolve, job.reject].into_iter().flatten() {
                self.root(JsValue::from_obj(o));
            }
            let result = self.call(JsValue::from_obj(job.func), job.this_val, &job.args);
            let result = match result {
                Ok(v) => {
                    if let Some(f) = job.resolve {
                        self.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[v])
                    } else {
                        Ok(v)
                    }
                }
                Err(JsException::Thrown(e)) if job.reject.is_some() => {
                    self.call(JsValue::from_obj(job.reject.unwrap()), JsValue::UNDEFINED, &[e])
                }
                other => other,
            };
            let step = match result {
                Ok(_) => Ok(()),
                Err(JsException::Thrown(e)) => {
                    self.root(e);
                    on_throw(self, e)
                }
                Err(JsException::BudgetExceeded) => Err(JsException::BudgetExceeded),
            };
            self.root_reset(mark);
            step?;
            count += 1;
        }
        Ok(count)
    }
    pub(crate) fn resolve_promise(&mut self, o: ObjId, v: JsValue) -> JsResult<()> {
        if v.as_obj() == Some(o) {
            let err = self.vm.new_error(ErrorKind::TypeError, "Promise cannot resolve to itself");
            self.vm.settle(o, Err(JsValue::from_obj(err)));
            return Ok(());
        }
        if v.is_object() {
            match self.get_v(v, Atom::THEN) {
                Ok(m) if self.vm.is_callable(m) => {
                    let (yes, no) = self.vm.resolving_functions(o);
                    self.vm.enqueue(
                        m.as_obj().unwrap(),
                        v,
                        vec![JsValue::from_obj(yes), JsValue::from_obj(no)],
                        None,
                        Some(no),
                    );
                    return Ok(());
                }
                Err(JsException::Thrown(e)) => {
                    self.vm.settle(o, Err(e));
                    return Ok(());
                }
                Err(e) => return Err(e),
                _ => {}
            }
        }
        self.vm.settle(o, Ok(v));
        Ok(())
    }
}
fn callable(cx: &mut JsContext, v: JsValue) -> JsResult<ObjId> {
    if cx.vm.is_callable(v) {
        Ok(v.as_obj().unwrap())
    } else {
        Err(cx.vm.type_error("Expected a callable function"))
    }
}
fn own(vm: &mut Vm, o: ObjId, key: Atom) -> JsValue {
    match vm.get_own(o, key) {
        Some((SlotValue::Data(v), _)) => v,
        _ => JsValue::UNDEFINED,
    }
}
fn save(vm: &mut Vm, o: ObjId, k: Atom, v: JsValue) {
    vm.define_value(o, k, v, PropFlags::DEFAULT);
}
fn capture(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let s = t.as_obj().unwrap();
    if !own(cx.vm, s, Atom::RESOLVE).is_undefined() || !own(cx.vm, s, Atom::REJECT).is_undefined() {
        return Err(cx.vm.type_error("Promise executor called twice"));
    }
    save(cx.vm, s, Atom::RESOLVE, arg(a, 0));
    save(cx.vm, s, Atom::REJECT, arg(a, 1));
    Ok(JsValue::UNDEFINED)
}
fn capability(cx: &mut JsContext, c: JsValue) -> JsResult<Capability> {
    let cap = if c.as_obj() == Some(cx.vm.realm.promise_ctor) {
        let (promise, resolve, reject) = cx.vm.create_promise();
        Capability { promise, resolve, reject }
    } else {
        if !cx.is_constructor(c) {
            return Err(cx.vm.type_error("Expected a promise constructor"));
        }
        let state = cx.vm.alloc_object(None, ObjectKind::Ordinary);
        cx.root(JsValue::from_obj(state));
        let executor = cx.vm.alloc_object(
            Some(cx.vm.realm.function_proto),
            ObjectKind::new_bound_fn(cx.vm.realm.capability_executor, JsValue::from_obj(state), vec![]),
        );
        // A GetCapabilitiesExecutor function: `length` 2 and an empty `name`.
        let flags = PropFlags(PropFlags::CONFIGURABLE);
        cx.vm.define_value(executor, Atom::LENGTH, JsValue::from_i32(2), flags);
        let name = cx.vm.new_string("");
        cx.vm.define_value(executor, Atom::NAME, name, flags);
        let p = cx.construct(c, &[JsValue::from_obj(executor)], c)?;
        let yes = own(cx.vm, state, Atom::RESOLVE);
        let no = own(cx.vm, state, Atom::REJECT);
        Capability { promise: p.as_obj().unwrap(), resolve: callable(cx, yes)?, reject: callable(cx, no)? }
    };
    for o in [cap.promise, cap.resolve, cap.reject] {
        cx.root(JsValue::from_obj(o));
    }
    Ok(cap)
}
fn species(cx: &mut JsContext, t: JsValue) -> JsResult<ObjId> {
    let d = cx.vm.realm.promise_ctor;
    let ctor = cx.get_v(t, Atom::CONSTRUCTOR)?;
    let species = super::species_override(cx, ctor, "Invalid promise constructor", "Invalid promise species")?;
    Ok(species.map_or(d, |s| cx.root(s).as_obj().unwrap()))
}
fn promise(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Promise requires new"));
    }
    let f = callable(cx, arg(a, 0))?;
    let proto = cx.prototype_for_new(nt, cx.vm.realm.promise_proto)?;
    let p = cx.vm.pending_promise(proto);
    cx.root(JsValue::from_obj(p));
    let (yes, no) = cx.vm.resolving_functions(p);
    cx.root(JsValue::from_obj(no));
    match cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[JsValue::from_obj(yes), JsValue::from_obj(no)]) {
        Err(JsException::Thrown(e)) => {
            cx.call(JsValue::from_obj(no), JsValue::UNDEFINED, &[e])?;
        }
        r => {
            r?;
        }
    }
    Ok(JsValue::from_obj(p))
}
fn then(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(o) = t.as_obj().filter(|o| matches!(cx.vm.heap.obj(*o).kind, ObjectKind::Promise(_))) else {
        return Err(cx.vm.type_error("Expected a promise"));
    };
    let ctor = species(cx, t)?;
    let next = capability(cx, JsValue::from_obj(ctor))?;
    let handler = |v: JsValue| v.as_obj().filter(|_| cx.vm.is_callable(v));
    let reaction = Reaction { yes: handler(arg(a, 0)), no: handler(arg(a, 1)), next };
    cx.vm.observe(o, reaction);
    Ok(JsValue::from_obj(next.promise))
}
fn then_method(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let method = cx.get_v(t, Atom::THEN)?;
    cx.call(method, t, a)
}
fn catch(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    then_method(cx, t, &[JsValue::UNDEFINED, arg(a, 0)])
}
fn finally(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if !t.is_object() {
        return Err(cx.vm.type_error("Expected an object"));
    }
    let ctor = species(cx, t)?;
    let f = arg(a, 0);
    let mut handlers = [f; 2];
    if let Some(on_finally) = f.as_obj().filter(|_| cx.vm.is_callable(f)) {
        for (i, h) in handlers.iter_mut().enumerate() {
            *h = JsValue::from_obj(
                cx.vm.helper(ObjectKind::PromiseFinallyThunk { on_finally, ctor, is_reject: i == 1 }, 1),
            );
            cx.root(*h);
        }
    }
    then_method(cx, t, &handlers)
}
fn resolve(cx: &mut JsContext, c: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if !c.is_object() {
        return Err(cx.vm.type_error("Expected an object"));
    }
    let v = arg(a, 0);
    if v.as_obj().is_some_and(|o| matches!(cx.vm.heap.obj(o).kind, ObjectKind::Promise(_)))
        && cx.get_v(v, Atom::CONSTRUCTOR)? == c
    {
        return Ok(v);
    }
    let cap = capability(cx, c)?;
    cx.call(JsValue::from_obj(cap.resolve), JsValue::UNDEFINED, &[v])?;
    Ok(JsValue::from_obj(cap.promise))
}
fn reject(cx: &mut JsContext, c: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = capability(cx, c)?;
    cx.call(JsValue::from_obj(cap.reject), JsValue::UNDEFINED, &[arg(a, 0)])?;
    Ok(JsValue::from_obj(cap.promise))
}
/// `Promise.try(f, ...args)` (ECMA-262 §27.2.4.8): calls `f` first; a throw
/// rejects through a fresh capability of `this`, while a normal completion
/// goes through `PromiseResolve(this, v)` (avoiding wrapping a same-constructor
/// promise).
fn promise_try(cx: &mut JsContext, c: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if !c.is_object() {
        return Err(cx.vm.type_error("Expected an object"));
    }
    let v = match cx.call(arg(a, 0), JsValue::UNDEFINED, a.get(1..).unwrap_or_default()) {
        Ok(v) => v,
        Err(JsException::Thrown(e)) => {
            cx.root(e);
            let cap = capability(cx, c)?;
            cx.call(JsValue::from_obj(cap.reject), JsValue::UNDEFINED, &[e])?;
            return Ok(JsValue::from_obj(cap.promise));
        }
        Err(e) => return Err(e),
    };
    cx.root(v);
    resolve(cx, c, &[v])
}
fn with_resolvers(cx: &mut JsContext, c: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = capability(cx, c)?;
    let o = cx.vm.new_object();
    let key = cx.vm.atoms.intern("promise");
    for (key, f) in [(key, cap.promise), (Atom::RESOLVE, cap.resolve), (Atom::REJECT, cap.reject)] {
        save(cx.vm, o, key, JsValue::from_obj(f));
    }
    Ok(JsValue::from_obj(o))
}
fn finish(cx: &mut JsContext, state: ObjId, any: bool) -> JsResult<()> {
    let n = own(cx.vm, state, Atom::SIZE).as_number().unwrap() - 1.;
    save(cx.vm, state, Atom::SIZE, JsValue::number(n));
    if n != 0. {
        return Ok(());
    }
    let mut list = own(cx.vm, state, Atom::VALUE);
    // A keyed combinator hands out a prototype-less object of its keys.
    if let (Some(keys), Some(values)) = (own(cx.vm, state, Atom::OWN_KEYS).as_obj(), list.as_obj()) {
        let result = cx.vm.alloc_object(None, ObjectKind::Ordinary);
        list = cx.root(JsValue::from_obj(result));
        for (i, key) in cx.vm.dense_elements(keys).cloned().unwrap_or_default().into_iter().enumerate() {
            let index = cx.index_key(i);
            let key = cx.to_property_key(key)?;
            let value = own(cx.vm, values, index);
            save(cx.vm, result, key, value);
        }
    }
    let (f, v) = if any {
        let e = cx.vm.new_error(ErrorKind::AggregateError, "All promises were rejected");
        cx.vm.define_value(e, Atom::ERRORS, list, PropFlags::HIDDEN);
        (own(cx.vm, state, Atom::REJECT), JsValue::from_obj(e))
    } else {
        (own(cx.vm, state, Atom::RESOLVE), list)
    };
    cx.call(f, JsValue::UNDEFINED, &[v])?;
    Ok(())
}
const ALL: u8 = 0;
const SETTLED: u8 = 1;
const ANY: u8 = 2;
const RACE: u8 = 3;
/// The constructor's `resolve` and a combinator's shared state: the list
/// of results and the count of elements that are still open, plus one.
fn combinator(cx: &mut JsContext, c: JsValue, cap: Capability) -> JsResult<(JsValue, ObjId, ObjId)> {
    let resolve = cx.get_v(c, Atom::RESOLVE)?;
    callable(cx, resolve)?;
    cx.root(resolve);
    let state = cx.vm.alloc_object(None, ObjectKind::Ordinary);
    cx.root(JsValue::from_obj(state));
    let list = cx.vm.new_array(vec![]);
    save(cx.vm, state, Atom::VALUE, JsValue::from_obj(list));
    save(cx.vm, state, Atom::SIZE, JsValue::from_i32(1));
    for (k, f) in [(Atom::RESOLVE, cap.resolve), (Atom::REJECT, cap.reject)] {
        save(cx.vm, state, k, JsValue::from_obj(f));
    }
    Ok((resolve, state, list))
}
/// Hooks the promise `p` of element `index` up to a combinator.
fn element<const MODE: u8>(cx: &mut JsContext, cap: Capability, state: ObjId, index: usize, p: JsValue) -> JsResult<()> {
    let (mut yes, mut no) = (cap.resolve, cap.reject);
    if MODE != RACE {
        let called = Rc::new(Cell::new(false));
        let n = own(cx.vm, state, Atom::SIZE).as_number().unwrap() + 1.;
        save(cx.vm, state, Atom::SIZE, JsValue::number(n));
        let mut handler = |mode| {
            let data = PromiseAllElemData { state, index, mode, called: called.clone() };
            cx.vm.helper(ObjectKind::PromiseAllElement(Box::new(data)), 1)
        };
        if MODE == ALL {
            yes = handler(PromiseElemMode::AllFulfill)
        }
        if MODE == SETTLED {
            yes = handler(PromiseElemMode::AllSettledFulfill);
            no = handler(PromiseElemMode::AllSettledReject)
        }
        if MODE == ANY {
            no = handler(PromiseElemMode::AnyReject)
        }
        cx.root(JsValue::from_obj(yes));
        cx.root(JsValue::from_obj(no));
    }
    then_method(cx, p, &[JsValue::from_obj(yes), JsValue::from_obj(no)])?;
    Ok(())
}
/// Rejects the combinator's promise with what `run` threw.
fn settle_run(cx: &mut JsContext, cap: Capability, run: JsResult<()>) -> JsResult<JsValue> {
    match run {
        Err(JsException::Thrown(e)) => {
            cx.call(JsValue::from_obj(cap.reject), JsValue::UNDEFINED, &[e])?;
        }
        r => r?,
    }
    Ok(JsValue::from_obj(cap.promise))
}
fn combine<const MODE: u8>(cx: &mut JsContext, c: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = capability(cx, c)?;
    let run = (|| {
        let (resolve, state, list) = combinator(cx, c, cap)?;
        let items = arg(a, 0);
        let method = cx.get_v(items, Atom::SYM_ITERATOR)?;
        super::iterator::consume(cx, items, method, |cx, v, index| {
            if MODE != RACE {
                cx.vm.push_literal_item(list, JsValue::UNDEFINED)?;
            }
            let p = cx.call(resolve, c, &[v])?;
            cx.root(p);
            element::<MODE>(cx, cap, state, index, p)
        })?;
        if MODE != RACE {
            finish(cx, state, MODE == ANY)?
        }
        Ok(())
    })();
    settle_run(cx, cap, run)
}
/// `Promise.allKeyed` and `Promise.allSettledKeyed`: the combinators over
/// the enumerable own properties of an object, string and symbol keys
/// alike; the result has the same keys and no prototype.
fn combine_keyed<const MODE: u8>(cx: &mut JsContext, c: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = capability(cx, c)?;
    let run = (|| {
        let (resolve, state, list) = combinator(cx, c, cap)?;
        let source = arg(a, 0);
        let Some(from) = source.as_obj() else {
            return Err(cx.vm.type_error("Expected an object of promises"));
        };
        let names = cx.vm.new_array(vec![]);
        save(cx.vm, state, Atom::OWN_KEYS, JsValue::from_obj(names));
        let keys = cx.mop_own_keys(from)?;
        cx.root_atoms(&keys);
        let mut index = 0;
        for k in keys {
            cx.vm.tick()?;
            if !cx.mop_get_own_prop(from, k)?.is_some_and(|d| d.enumerable == Some(true)) {
                continue;
            }
            let v = cx.get_prop(from, k, source)?;
            let mark = cx.root_mark();
            cx.root(v);
            let p = cx.call(resolve, c, &[v])?;
            cx.root(p);
            let name = cx.vm.atom_to_value(k);
            cx.vm.push_literal_item(names, name)?;
            cx.vm.push_literal_item(list, JsValue::UNDEFINED)?;
            element::<MODE>(cx, cap, state, index, p)?;
            index += 1;
            cx.root_reset(mark);
        }
        finish(cx, state, false)
    })();
    settle_run(cx, cap, run)
}
pub(crate) fn invoke_internal(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    match &cx.vm.heap.obj(t.as_obj().unwrap()).kind {
        ObjectKind::PromiseResolver { promise, is_reject, resolved } => {
            if resolved.replace(true) {
                return Ok(JsValue::UNDEFINED);
            }
            let p = *promise;
            if *is_reject {
                cx.vm.settle(p, Err(v))
            } else {
                cx.resolve_promise(p, v)?
            }
        }
        ObjectKind::PromiseValueThunk { value, is_throw } => {
            return if *is_throw { Err(JsException::Thrown(*value)) } else { Ok(*value) }
        }
        ObjectKind::PromiseFinallyThunk { on_finally, ctor, is_reject } => {
            let (f, c, throws) = (*on_finally, *ctor, *is_reject);
            let result = cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[])?;
            cx.root(result);
            let p = resolve(cx, JsValue::from_obj(c), &[result])?;
            cx.root(p);
            let thunk = cx.vm.helper(ObjectKind::PromiseValueThunk { value: v, is_throw: throws }, 0);
            cx.root(JsValue::from_obj(thunk));
            return then_method(cx, p, &[JsValue::from_obj(thunk)]);
        }
        ObjectKind::PromiseAllElement(data) => {
            if data.called.replace(true) {
                return Ok(JsValue::UNDEFINED);
            }
            let (s, i, m) = (data.state, data.index, data.mode);
            let list = own(cx.vm, s, Atom::VALUE).as_obj().unwrap();
            let value = if matches!(m, PromiseElemMode::AllSettledFulfill | PromiseElemMode::AllSettledReject) {
                let ok = m == PromiseElemMode::AllSettledFulfill;
                let record = cx.vm.new_object();
                let k = cx.vm.atoms.intern("status");
                let status = cx.vm.new_string(if ok { "fulfilled" } else { "rejected" });
                save(cx.vm, record, k, status);
                let k = if ok { Atom::VALUE } else { cx.vm.atoms.intern("reason") };
                save(cx.vm, record, k, v);
                JsValue::from_obj(record)
            } else {
                v
            };
            let key = cx.index_key(i);
            save(cx.vm, list, key, value);
            finish(cx, s, m == PromiseElemMode::AnyReject)?;
        }
        _ => unreachable!(),
    }
    Ok(JsValue::UNDEFINED)
}
pub(super) fn install(vm: &mut Vm) {
    let proto = vm.new_object();
    vm.realm.promise_proto = proto;
    let ctor = constructor(vm, "Promise", 1, promise, proto);
    vm.realm.promise_ctor = ctor;
    vm.realm.capability_executor = vm.new_native_fn("", 2, capture, false);
    super::species(vm, ctor);
    vm.define_tag(proto, "Promise");
    methods(vm, proto, &[("then", 2, then), ("catch", 1, catch), ("finally", 1, finally)]);
    methods(
        vm,
        ctor,
        &[
            ("resolve", 1, resolve),
            ("reject", 1, reject),
            ("all", 1, combine::<ALL>),
            ("allSettled", 1, combine::<SETTLED>),
            ("allKeyed", 1, combine_keyed::<ALL>),
            ("allSettledKeyed", 1, combine_keyed::<SETTLED>),
            ("any", 1, combine::<ANY>),
            ("race", 1, combine::<RACE>),
            ("withResolvers", 0, with_resolvers),
            ("try", 1, promise_try),
        ],
    );
    methods(
        vm,
        vm.global,
        &[("queueMicrotask", 1, |cx, _, a| {
            let f = callable(cx, arg(a, 0))?;
            cx.vm.enqueue_call(f, JsValue::UNDEFINED, vec![]);
            Ok(JsValue::UNDEFINED)
        })],
    );
}

impl JsContext<'_> {
    /// Intrinsic promise, resolve and reject in the current realm, rooted for
    /// this host call. Matches the native call limits of Promise.withResolvers.
    pub fn promise_capability(&mut self) -> JsResult<(ObjId, ObjId, ObjId)> {
        if self.vm.native_depth >= crate::vm::MAX_NATIVE_DEPTH || self.vm.native_stack_remaining() == 0 {
            return Err(self.vm.range_error("Maximum call stack size exceeded"));
        }
        let ctor = JsValue::from_obj(self.vm.realm.promise_ctor);
        let cap = capability(self, ctor)?;
        self.vm.arm_pending_safepoint();
        Ok((cap.promise, cap.resolve, cap.reject))
    }

    pub(crate) fn promise_for_await(&mut self,v:JsValue)->JsResult<ObjId> {
        let c=JsValue::from_obj(self.vm.realm.promise_ctor);
        Ok(resolve(self,c,&[v])?.as_obj().unwrap())
    }

    pub(crate) fn await_handlers(&mut self,p:ObjId,yes:ObjId,no:Option<ObjId>)->JsValue {
        let (promise,resolve,reject)=self.vm.create_promise();
        // Internal: nothing can attach to it, so a throwing handler is not
        // an unhandled rejection of its own.
        if let ObjectKind::Promise(d)=&mut self.vm.heap.obj_mut(promise).kind { d.handled=true; }
        self.vm.observe(p,Reaction{yes:Some(yes),no,next:Capability{promise,resolve,reject}});
        JsValue::from_obj(promise)
    }
}
