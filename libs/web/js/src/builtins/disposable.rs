//! Explicit resource management: `DisposableStack`, `AsyncDisposableStack`,
//! `%AsyncIteratorPrototype%[@@asyncDispose]`, and the resource rules the
//! `using` declarations share with them (`vm/dispose.rs`).

use super::async_driver::{self, AsyncTask, Step};
use super::regexp::get_method;
use super::{arg, constructor, getter, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsException, JsResult};
use crate::gc::GcTracer;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

/// A promise rejected with what `e` threw: how a built-in that returns a
/// promise reports a failed argument or receiver check.
pub(crate) fn rejected(cx: &mut JsContext<'_>, e: JsException) -> JsResult<JsValue> {
    let JsException::Thrown(v) = e else { return Err(e) };
    let promise = cx.vm.pending_promise(cx.vm.realm.promise_proto);
    cx.vm.settle(promise, Err(v));
    Ok(JsValue::from_obj(promise))
}

pub struct DisposableData {
    pub is_async: bool,
    pub disposed: bool,
    /// What to dispose, in the order it was added; disposal pops.
    pub entries: Vec<DisposeEntry>,
}

impl DisposableData {
    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.entries.len() * std::mem::size_of::<DisposeEntry>()
    }
}

#[derive(Clone, Copy)]
pub enum DisposeEntry {
    /// `use(value)`: `method.call(value)`. An async stack records `null` and
    /// `undefined` with no method, and marks a value that only has
    /// `@@dispose` as not `awaited`: its result is then never awaited.
    Method { value: JsValue, method: JsValue, awaited: bool },
    /// `adopt(value, onDispose)`: `onDispose(value)`.
    Adopt { value: JsValue, on_dispose: JsValue },
    /// `defer(onDispose)`: `onDispose()`.
    Defer { on_dispose: JsValue },
}

impl DisposeEntry {
    pub(crate) fn trace(&self, t: &mut GcTracer<'_>) {
        match *self {
            DisposeEntry::Method { value, method, .. } => [value, method].map(|v| t.mark_value(v)),
            DisposeEntry::Adopt { value, on_dispose } => [value, on_dispose].map(|v| t.mark_value(v)),
            DisposeEntry::Defer { on_dispose } => [on_dispose, on_dispose].map(|v| t.mark_value(v)),
        };
    }

    /// Calls the entry's dispose function; the call keeps its operands alive.
    fn run(self, cx: &mut JsContext<'_>) -> JsResult<JsValue> {
        match self {
            DisposeEntry::Method { value, method, .. } => cx.call(method, value, &[]),
            DisposeEntry::Adopt { value, on_dispose } => cx.call(on_dispose, JsValue::UNDEFINED, &[value]),
            DisposeEntry::Defer { on_dispose } => cx.call(on_dispose, JsValue::UNDEFINED, &[]),
        }
    }

    /// False only for the `@@dispose` fallback of an async resource.
    fn awaited(self) -> bool {
        !matches!(self, DisposeEntry::Method { awaited: false, .. })
    }
}

/// `disposeAsync()` in flight: the stack it empties and the spec's
/// `completion`, `needsAwait` and `hasAwaited`.
pub struct DisposeAsync {
    stack: ObjId,
    error: Option<JsValue>,
    needs_await: bool,
    has_awaited: bool,
}

impl DisposeAsync {
    pub(crate) fn trace(&self, t: &mut GcTracer<'_>) {
        t.mark_obj(self.stack);
        if let Some(e) = self.error {
            t.mark_value(e);
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        0
    }
}

const SYNC: usize = 0;
const ASYNC: usize = 1;
const NAMES: [&str; 2] = ["DisposableStack", "AsyncDisposableStack"];

pub(super) fn install(vm: &mut Vm) {
    let tables: [(crate::vm::NativeCallback, &[super::MethodDef], crate::vm::NativeCallback, Atom); 2] = [
        (
            construct::<SYNC>,
            &[("use", 1, use_value::<SYNC>), ("adopt", 2, adopt::<SYNC>), ("defer", 1, defer::<SYNC>),
              ("move", 0, move_stack::<SYNC>), ("dispose", 0, dispose)],
            disposed::<SYNC>,
            Atom::SYM_DISPOSE,
        ),
        (
            construct::<ASYNC>,
            &[("use", 1, use_value::<ASYNC>), ("adopt", 2, adopt::<ASYNC>), ("defer", 1, defer::<ASYNC>),
              ("move", 0, move_stack::<ASYNC>), ("disposeAsync", 0, dispose_async)],
            disposed::<ASYNC>,
            Atom::SYM_ASYNC_DISPOSE,
        ),
    ];
    for (k, (ctor, defs, disposed, symbol)) in tables.into_iter().enumerate() {
        let proto = vm.new_object();
        vm.realm.disposable_protos[k] = proto;
        constructor(vm, NAMES[k], 0, ctor, proto);
        methods(vm, proto, defs);
        // `@@dispose` and `@@asyncDispose` are the `dispose` and
        // `disposeAsync` function objects themselves.
        let key = vm.atoms.intern(defs[4].0);
        if let Some((crate::object::SlotValue::Data(f), _)) = vm.get_own(proto, key) {
            vm.define_value(proto, symbol, f, PropFlags::HIDDEN);
        }
        let key = vm.atoms.intern("disposed");
        getter(vm, proto, key, "get disposed", disposed);
        let tag = vm.new_string(NAMES[k]);
        vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    }
    let close = vm.new_native_fn("[Symbol.asyncDispose]", 0, async_iterator_dispose, false);
    vm.define_value(vm.realm.async_iterator_proto, Atom::SYM_ASYNC_DISPOSE, JsValue::from_obj(close), PropFlags::HIDDEN);
}

/// The list a `using` region keeps in its frame: the `needsAwait` (1) and
/// `hasAwaited` (2) flags, then a value, a method and a hint per resource.
pub(crate) fn new_resource_list(vm: &mut Vm) -> JsValue {
    JsValue::from_obj(vm.new_array(vec![JsValue::from_i32(0)]))
}

/// `CreateDisposableResource` without a given method: the dispose method of
/// `value` and whether its result is awaited. `None`: nothing to record (a
/// nullish value of a sync declaration). An async declaration records a
/// nullish value with no method, so that its disposal still awaits once.
pub(crate) fn dispose_method(cx: &mut JsContext<'_>, value: JsValue, is_async: bool) -> JsResult<Option<(JsValue, bool)>> {
    if value.is_nullish() {
        return Ok(is_async.then_some((JsValue::UNDEFINED, true)));
    }
    if !value.is_object() {
        return Err(cx.vm.type_error("A disposable resource must be an object, null or undefined"));
    }
    if is_async {
        if let Some(method) = get_method(cx, value, Atom::SYM_ASYNC_DISPOSE)? {
            return Ok(Some((cx.root(method), true)));
        }
    }
    let Some(method) = get_method(cx, value, Atom::SYM_DISPOSE)? else {
        let what = if is_async { "[Symbol.asyncDispose] or [Symbol.dispose]" } else { "[Symbol.dispose]" };
        return Err(cx.vm.type_error(&format!("The resource has no {what} method")));
    };
    Ok(Some((cx.root(method), false)))
}

/// The completion after a disposal threw `error`: over a pending throw it is
/// a `SuppressedError` holding both.
pub(crate) fn merge(vm: &mut Vm, pending: Option<JsValue>, error: JsValue) -> JsValue {
    let Some(suppressed) = pending else { return error };
    let proto = vm.realm.error_protos[ErrorKind::SuppressedError as usize];
    let stack = format!("SuppressedError\n{}", vm.capture_stack());
    let obj = vm.alloc_object(Some(proto), ObjectKind::Error);
    vm.set_error_stack(obj, &stack);
    for (name, v) in [("error", error), ("suppressed", suppressed)] {
        let key = vm.atoms.intern(name);
        vm.define_value(obj, key, v, PropFlags::HIDDEN);
    }
    JsValue::from_obj(obj)
}

fn construct<const K: usize>(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error(&format!("{} requires new", NAMES[K])));
    }
    let proto = cx.prototype_for_new(nt, cx.vm.realm.disposable_protos[K])?;
    Ok(new_stack(cx.vm, proto, K == ASYNC, Vec::new()))
}

fn new_stack(vm: &mut Vm, proto: ObjId, is_async: bool, entries: Vec<DisposeEntry>) -> JsValue {
    let data = DisposableData { is_async, disposed: false, entries };
    vm.heap.note_alloc(data.bytes());
    JsValue::from_obj(vm.alloc_object(Some(proto), ObjectKind::DisposableStack(Box::new(data))))
}

fn data(vm: &mut Vm, id: ObjId) -> &mut DisposableData {
    match &mut vm.heap.obj_mut(id).kind {
        ObjectKind::DisposableStack(data) => data,
        _ => unreachable!("checked by this_stack"),
    }
}

/// `this` when it is a stack of kind `k`.
fn this_stack(cx: &mut JsContext<'_>, this: JsValue, k: usize) -> JsResult<ObjId> {
    match this.as_obj() {
        Some(id) if matches!(&cx.vm.heap.obj(id).kind, ObjectKind::DisposableStack(d) if d.is_async == (k == ASYNC)) => Ok(id),
        _ => Err(cx.vm.type_error(&format!("Receiver is not a {}", NAMES[k]))),
    }
}

/// `this` when it is a stack of kind `k` that can still take resources.
fn pending_stack(cx: &mut JsContext<'_>, this: JsValue, k: usize) -> JsResult<ObjId> {
    let id = this_stack(cx, this, k)?;
    if data(cx.vm, id).disposed {
        return Err(cx.vm.reference_error(&format!("The {} is already disposed", NAMES[k])));
    }
    Ok(id)
}

fn push(vm: &mut Vm, id: ObjId, entry: DisposeEntry) {
    vm.heap.note_alloc(std::mem::size_of::<DisposeEntry>());
    data(vm, id).entries.push(entry);
}

fn use_value<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = pending_stack(cx, this, K)?;
    let value = arg(args, 0);
    if let Some((method, awaited)) = dispose_method(cx, value, K == ASYNC)? {
        push(cx.vm, id, DisposeEntry::Method { value, method, awaited });
    }
    Ok(value)
}

fn on_dispose(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<JsValue> {
    if cx.vm.is_callable(v) { Ok(v) } else { Err(cx.vm.type_error("onDispose is not a function")) }
}

fn adopt<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = pending_stack(cx, this, K)?;
    let (value, on_dispose) = (arg(args, 0), on_dispose(cx, arg(args, 1))?);
    push(cx.vm, id, DisposeEntry::Adopt { value, on_dispose });
    Ok(value)
}

fn defer<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = pending_stack(cx, this, K)?;
    let on_dispose = on_dispose(cx, arg(args, 0))?;
    push(cx.vm, id, DisposeEntry::Defer { on_dispose });
    Ok(JsValue::UNDEFINED)
}

/// `move()`: a new stack of the intrinsic kind takes the resources and this
/// one is disposed without running them.
fn move_stack<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = pending_stack(cx, this, K)?;
    let old = data(cx.vm, id);
    old.disposed = true;
    let entries = std::mem::take(&mut old.entries);
    let proto = cx.vm.realm.disposable_protos[K];
    Ok(new_stack(cx.vm, proto, K == ASYNC, entries))
}

fn disposed<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = this_stack(cx, this, K)?;
    Ok(JsValue::from_bool(data(cx.vm, id).disposed))
}

/// `DisposableStack.prototype.dispose()`: runs the entries last first, each
/// once, and throws what they threw, folded into `SuppressedError`s.
fn dispose(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = this_stack(cx, this, SYNC)?;
    if std::mem::replace(&mut data(cx.vm, id).disposed, true) {
        return Ok(JsValue::UNDEFINED);
    }
    let mut error = None;
    // An entry leaves the stack before it runs; nothing can add one now.
    while let Some(entry) = data(cx.vm, id).entries.pop() {
        cx.vm.tick()?;
        match entry.run(cx) {
            Ok(_) => {}
            Err(JsException::Thrown(e)) => {
                let merged = merge(cx.vm, error, e);
                error = Some(cx.root(merged));
            }
            Err(e) => return Err(e),
        }
    }
    match error {
        Some(e) => Err(JsException::Thrown(e)),
        None => Ok(JsValue::UNDEFINED),
    }
}

/// A promise already resolved with `undefined`.
fn resolved_undefined(vm: &mut Vm) -> JsValue {
    let promise = vm.pending_promise(vm.realm.promise_proto);
    vm.settle(promise, Ok(JsValue::UNDEFINED));
    JsValue::from_obj(promise)
}

/// `AsyncDisposableStack.prototype.disposeAsync()`: a wrong receiver is a
/// rejected promise and a disposed stack a promise resolved with `undefined`;
/// otherwise the disposal runs on the native async driver.
fn dispose_async(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let stack = match this_stack(cx, this, ASYNC) {
        Ok(id) => id,
        Err(e) => return rejected(cx, e),
    };
    if std::mem::replace(&mut data(cx.vm, stack).disposed, true) {
        // Disposed before, or by a `disposeAsync()` still in flight: that
        // call owns the entries left, and this one runs none of them.
        return Ok(resolved_undefined(cx.vm));
    }
    let task = DisposeAsync { stack, error: None, needs_await: false, has_awaited: false };
    async_driver::start(cx, AsyncTask::Dispose(task))
}

/// One step of `disposeAsync`: `input` is the settlement of the result the
/// last entry gave. Runs entries until one has a result to await.
pub(crate) fn dispose_async_step(cx: &mut JsContext<'_>, state: ObjId, input: Result<JsValue, JsValue>) -> JsResult<Step> {
    fn task(vm: &mut Vm, state: ObjId) -> &mut DisposeAsync {
        match &mut vm.heap.obj_mut(state).kind {
            ObjectKind::NativeAsync(data) => match &mut data.task {
                AsyncTask::Dispose(task) => task,
                _ => unreachable!("a dispose task"),
            },
            _ => unreachable!("a native async state"),
        }
    }
    let fail = |cx: &mut JsContext<'_>, e: JsValue| {
        let pending = task(cx.vm, state).error;
        let merged = merge(cx.vm, pending, e);
        task(cx.vm, state).error = Some(merged);
    };
    if let Err(e) = input {
        fail(cx, e);
    }
    loop {
        cx.vm.tick()?;
        let stack = task(cx.vm, state).stack;
        let Some(entry) = data(cx.vm, stack).entries.pop() else {
            let t = task(cx.vm, state);
            if t.needs_await && !std::mem::replace(&mut t.has_awaited, true) {
                return Ok(Step::Await(JsValue::UNDEFINED));
            }
            return match t.error {
                Some(e) => Err(JsException::Thrown(e)),
                None => Ok(Step::Done(JsValue::UNDEFINED)),
            };
        };
        if matches!(entry, DisposeEntry::Method { method, .. } if method.is_undefined()) {
            task(cx.vm, state).needs_await = true;
            continue;
        }
        let awaited = match entry.run(cx) {
            Ok(v) if entry.awaited() => v,
            Ok(_) => JsValue::UNDEFINED,
            // The `@@dispose` fallback never throws to its caller: the throw
            // is the rejection of what is awaited.
            Err(e @ JsException::Thrown(_)) if !entry.awaited() => rejected(cx, e)?,
            Err(JsException::Thrown(e)) => {
                cx.root(e);
                fail(cx, e);
                continue;
            }
            Err(e) => return Err(e),
        };
        task(cx.vm, state).has_awaited = true;
        return Ok(Step::Await(awaited));
    }
}

/// `%AsyncIteratorPrototype%[@@asyncDispose]()`: calls `return()` and
/// resolves with `undefined` once its result settles.
fn async_iterator_dispose(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let closed = (|| {
        let Some(method) = get_method(cx, this, Atom::RETURN)? else { return Ok(None) };
        cx.root(method);
        let result = cx.call(method, this, &[])?;
        cx.root(result);
        cx.promise_for_await(result).map(Some)
    })();
    match closed {
        Ok(Some(promise)) => {
            cx.root(JsValue::from_obj(promise));
            let unwrap = cx.vm.helper(ObjectKind::PromiseValueThunk { value: JsValue::UNDEFINED, is_throw: false }, 1);
            Ok(cx.await_handlers(promise, unwrap, None))
        }
        Ok(None) => Ok(resolved_undefined(cx.vm)),
        Err(e) => rejected(cx, e),
    }
}
