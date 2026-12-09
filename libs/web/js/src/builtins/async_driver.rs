//! A driver for built-ins that await: the native counterpart of an async
//! function's frame, and `Array.fromAsync` on top of it.
//!
//! A task is a small state machine held in an `ObjectKind::NativeAsync`
//! object. `step` runs it up to its next await and hangs the two bound
//! continuations (`Realm::async_steps`) on the awaited promise; they are the
//! only references to the state. Each step either suspends once or settles
//! the task's promise once, and a throw inside a step rejects that promise.

use super::disposable::DisposeAsync;
use super::iterator::IteratorRecord;
use super::object::PropDesc;
use super::regexp::get_method;
use super::{arg, methods};
use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::gc::GcTracer;
use crate::object::{AsyncFromSyncData, ObjectKind};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub enum AsyncTask {
    FromAsync(FromAsync),
    Dispose(DisposeAsync),
}

pub struct AsyncState {
    pub task: AsyncTask,
    pub resolve: ObjId,
    pub reject: ObjId,
}

impl AsyncState {
    pub(crate) fn trace(&self, t: &mut GcTracer<'_>) {
        t.mark_obj(self.resolve);
        t.mark_obj(self.reject);
        match &self.task {
            AsyncTask::FromAsync(f) => [f.ctor, f.source, f.next, f.mapper, f.this_arg, f.target, f.pending].into_iter().for_each(|v| t.mark_value(v)),
            AsyncTask::Dispose(d) => d.trace(t),
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + if let AsyncTask::Dispose(d) = &self.task { d.bytes() } else { 0 }
    }
}

/// What a task does at the end of a step.
pub(crate) enum Step {
    /// Await this value; the next step gets its settlement.
    Await(JsValue),
    /// Resolve the task's promise with this value.
    Done(JsValue),
}

pub(super) fn install(vm: &mut Vm) {
    vm.realm.async_steps = [vm.new_native_fn("", 1, resume::<false>, false), vm.new_native_fn("", 1, resume::<true>, false)];
    let ctor = vm.realm.array_ctor;
    methods(vm, ctor, &[("fromAsync", 1, from_async)]);
}

/// Starts `task`: runs it to its first await and returns its promise.
pub(crate) fn start(cx: &mut JsContext<'_>, task: AsyncTask) -> JsResult<JsValue> {
    let promise = cx.vm.pending_promise(cx.vm.realm.promise_proto);
    cx.root(JsValue::from_obj(promise));
    let (resolve, reject) = cx.vm.resolving_functions(promise);
    let state = AsyncState { task, resolve, reject };
    cx.vm.heap.note_alloc(state.bytes());
    let state = cx.vm.alloc_object(None, ObjectKind::NativeAsync(Box::new(state)));
    cx.root(JsValue::from_obj(state));
    step(cx, state, Ok(JsValue::UNDEFINED))?;
    Ok(JsValue::from_obj(promise))
}

/// `Await(awaited)`: `PromiseResolve`, then the state's two continuations as
/// the promise's reactions.
fn suspend(cx: &mut JsContext<'_>, state: ObjId, awaited: JsValue) -> JsResult<()> {
    cx.root(awaited);
    let promise = cx.promise_for_await(awaited)?;
    cx.root(JsValue::from_obj(promise));
    let bound_this = JsValue::from_obj(state);
    let [yes, no] = cx.vm.realm.async_steps.map(|target| {
        let bound = cx.vm.helper(ObjectKind::new_bound_fn(target, bound_this, Vec::new()), 1);
        cx.vm.temp_roots.push(JsValue::from_obj(bound));
        bound
    });
    cx.await_handlers(promise, yes, Some(no));
    Ok(())
}

/// Runs the task of `state` with the settlement of what it awaited, until it
/// awaits again or ends. Only a spent budget is an error of the step itself.
pub(crate) fn step(cx: &mut JsContext<'_>, state: ObjId, mut input: Result<JsValue, JsValue>) -> JsResult<()> {
    loop {
        cx.vm.tick()?;
        let (Ok(v) | Err(v)) = input;
        cx.root(v);
        let ObjectKind::NativeAsync(data) = &cx.vm.heap.obj(state).kind else { unreachable!() };
        let (resolve, reject) = (data.resolve, data.reject);
        let outcome = match &data.task {
            AsyncTask::FromAsync(task) => {
                let mut task = *task;
                let outcome = from_async_step(cx, &mut task, input);
                if let ObjectKind::NativeAsync(data) = &mut cx.vm.heap.obj_mut(state).kind {
                    data.task = AsyncTask::FromAsync(task);
                }
                outcome
            }
            AsyncTask::Dispose(_) => super::disposable::dispose_async_step(cx, state, input),
        };
        let (settle, v) = match outcome {
            // An awaited value that cannot become a promise is the await's
            // rejection, which the task sees in its next step.
            Ok(Step::Await(v)) => match suspend(cx, state, v) {
                Err(JsException::Thrown(e)) => {
                    input = Err(e);
                    continue;
                }
                done => return done,
            },
            Ok(Step::Done(v)) => (resolve, v),
            Err(JsException::Thrown(e)) => (reject, e),
            Err(e) => return Err(e),
        };
        cx.root(v);
        cx.call(JsValue::from_obj(settle), JsValue::UNDEFINED, &[v])?;
        return Ok(());
    }
}

/// The continuation of an await: `this` is the state, bound.
fn resume<const REJECTED: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(args, 0);
    if let Some(state) = this.as_obj().filter(|o| matches!(cx.vm.heap.obj(*o).kind, ObjectKind::NativeAsync(_))) {
        step(cx, state, if REJECTED { Err(v) } else { Ok(v) })?;
    }
    Ok(JsValue::UNDEFINED)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    /// Awaiting the iterator's next result.
    IterNext,
    /// Awaiting the mapped value of an iterator item.
    IterMapped,
    /// Awaiting the iterator's `return()` before rejecting with `pending`.
    Closing,
    /// Awaiting element `index` of an array-like.
    LikeValue,
    LikeMapped,
}

/// `Array.fromAsync(asyncItems, mapfn, thisArg)` in flight.
#[derive(Clone, Copy)]
pub struct FromAsync {
    phase: Phase,
    /// The `this` of the call: the constructor of the result, if it is one.
    ctor: JsValue,
    /// `asyncItems`, then the iterator or the array-like object.
    source: JsValue,
    next: JsValue,
    mapper: JsValue,
    this_arg: JsValue,
    /// The array being filled.
    target: JsValue,
    index: usize,
    len: usize,
    /// The error a closing iterator is rejected with.
    pending: JsValue,
}

fn from_async(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let u = JsValue::UNDEFINED;
    let task = FromAsync {
        phase: Phase::Start, ctor: this, source: arg(args, 0), next: u, mapper: arg(args, 1), this_arg: arg(args, 2),
        target: u, index: 0, len: 0, pending: u,
    };
    start(cx, AsyncTask::FromAsync(task))
}

/// The part of `Array.fromAsync` before its first await: the iterator (an
/// async one, or a sync one behind the async-from-sync adapter) or the
/// array-like, and the result array.
fn from_async_setup(cx: &mut JsContext<'_>, t: &mut FromAsync) -> JsResult<()> {
    if !t.mapper.is_undefined() && !cx.vm.is_callable(t.mapper) {
        return Err(cx.vm.type_error("Array.fromAsync: the mapping argument is not a function"));
    }
    let items = t.source;
    let asynchronous = get_method(cx, items, Atom::SYM_ASYNC_ITERATOR)?;
    let method = if asynchronous.is_some() { asynchronous } else { get_method(cx, items, Atom::SYM_ITERATOR)? };
    let construct = cx.is_constructor(t.ctor);
    if let Some(method) = method {
        cx.root(method);
        let mut record = IteratorRecord::from_method(cx, items, method)?;
        if asynchronous.is_none() {
            let adapter = ObjectKind::AsyncFromSync(Box::new(AsyncFromSyncData { iterator: record.object, next: record.next }));
            let object = JsValue::from_obj(cx.vm.alloc_object(Some(cx.vm.realm.async_from_sync_proto), adapter));
            record = IteratorRecord { object: cx.root(object), next: cx.get_v(object, Atom::NEXT)? };
        }
        (t.source, t.next) = (record.object, cx.root(record.next));
        t.target = if construct { cx.construct(t.ctor, &[], t.ctor)? } else { JsValue::from_obj(cx.vm.new_array(Vec::new())) };
        t.phase = Phase::IterNext;
    } else {
        let source = JsValue::from_obj(cx.to_object(items)?);
        t.source = cx.root(source);
        t.len = cx.length_of(source)?;
        t.target = if construct {
            cx.construct(t.ctor, &[JsValue::number(t.len as f64)], t.ctor)?
        } else {
            let Ok(len) = u32::try_from(t.len) else { return Err(cx.vm.range_error("Invalid array length")) };
            let array = cx.vm.new_array(Vec::new());
            cx.vm.set_array_length(array, len);
            JsValue::from_obj(array)
        };
        t.phase = Phase::LikeValue;
    }
    if !t.target.is_object() {
        return Err(cx.vm.type_error("The constructor did not return an object"));
    }
    cx.root(t.target);
    Ok(())
}

/// `AsyncIteratorClose` for the throw `error`: awaits `return()`'s result,
/// then rejects with `error` whatever closing did.
fn from_async_close(cx: &mut JsContext<'_>, t: &mut FromAsync, error: JsException) -> JsResult<Step> {
    let JsException::Thrown(e) = error else { return Err(error) };
    t.pending = cx.root(e);
    t.phase = Phase::Closing;
    let returned = cx.get_v(t.source, Atom::RETURN).and_then(|method| {
        if method.is_nullish() { Ok(None) } else { cx.call(method, t.source, &[]).map(Some) }
    });
    match returned {
        Ok(Some(v)) => Ok(Step::Await(v)),
        Ok(None) | Err(JsException::Thrown(_)) => Err(error),
        Err(e) => Err(e),
    }
}

fn from_async_step(cx: &mut JsContext<'_>, t: &mut FromAsync, input: Result<JsValue, JsValue>) -> JsResult<Step> {
    let define = |cx: &mut JsContext<'_>, t: &mut FromAsync, v: JsValue| {
        let key = cx.index_key(t.index);
        cx.root_atom(key);
        if !cx.mop_define_own_prop(t.target.as_obj().expect("target"), key, PropDesc::data(v))? {
            return Err(cx.vm.type_error(&format!("Cannot define element {} of the result", t.index)));
        }
        t.index += 1;
        Ok(())
    };
    let map = |cx: &mut JsContext<'_>, t: &FromAsync, v: JsValue| cx.call(t.mapper, t.this_arg, &[v, JsValue::number(t.index as f64)]);
    match (t.phase, input) {
        (Phase::Start, _) => from_async_setup(cx, t)?,
        (Phase::Closing, _) => return Err(JsException::Thrown(t.pending)),
        // A rejected mapped value closes the iterator; any other rejection
        // is the result.
        (Phase::IterMapped, Err(e)) => return from_async_close(cx, t, JsException::Thrown(e)),
        (_, Err(e)) => return Err(JsException::Thrown(e)),
        // An iterator result, or the mapped value of the one before.
        (Phase::IterNext | Phase::IterMapped, Ok(mut v)) => {
            if t.phase == Phase::IterNext {
                if !v.is_object() {
                    return Err(cx.vm.type_error("Iterator result must be an object"));
                }
                let done = cx.get_v(v, Atom::DONE)?;
                if cx.vm.truthy(done) {
                    cx.set_or_throw(t.target, Atom::LENGTH, JsValue::number(t.index as f64))?;
                    return Ok(Step::Done(t.target));
                }
                v = cx.get_v(v, Atom::VALUE)?;
                cx.root(v);
                if !t.mapper.is_undefined() {
                    t.phase = Phase::IterMapped;
                    return map(cx, t, v).map(Step::Await).or_else(|e| from_async_close(cx, t, e));
                }
            }
            t.phase = Phase::IterNext;
            if let Err(e) = define(cx, t, v) {
                return from_async_close(cx, t, e);
            }
        }
        (Phase::LikeValue, Ok(v)) if !t.mapper.is_undefined() => {
            t.phase = Phase::LikeMapped;
            return map(cx, t, v).map(Step::Await);
        }
        (Phase::LikeValue | Phase::LikeMapped, Ok(v)) => {
            define(cx, t, v)?;
            t.phase = Phase::LikeValue;
        }
    }
    // The next thing to await: the iterator's next result, or the next element.
    match t.phase {
        Phase::IterNext => return cx.call(t.next, t.source, &[]).map(Step::Await),
        _ if t.index < t.len => return cx.get_index(t.source, t.index).map(Step::Await),
        _ => {}
    }
    cx.set_or_throw(t.target, Atom::LENGTH, JsValue::number(t.len as f64))?;
    Ok(Step::Done(t.target))
}
