//! `Iterator`, its prototype methods and the iterator helper objects
//! (ECMA-262 §27.1.3 and §27.1.4).
//!
//! A helper is a small state machine, not a generator: one `next()` runs one
//! step against the underlying iterator. Cost per step: one native call, one
//! underlying `next` call, the callback, one result object.

use super::iterator::{close, result, IteratorRecord};
use super::object::PropDesc;
use super::{arg, methods};
use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, NativeCallback, Vm};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HelperKind {
    Map,
    Filter,
    Take,
    Drop,
    FlatMap,
    /// `Iterator.from` around an object that does not inherit from
    /// `Iterator.prototype`.
    Wrap,
    /// `Iterator.concat`: `underlying` is an internal Array of each
    /// iterable's `@@iterator` method and the iterable, `counter` the next
    /// pair, and `inner` the iterator that is open. The Array is no
    /// iterator: it is never stepped or closed.
    Concat,
    /// `chunks` and `windows`: see `iterator_more`.
    Chunks,
    Windows,
    /// `Iterator.zip` and `Iterator.zipKeyed`: see `iterator_zip`.
    Zip,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HelperState {
    Start,
    Yielded,
    Running,
    Done,
}

pub struct HelperData {
    pub kind: HelperKind,
    pub state: HelperState,
    pub underlying: JsValue,
    /// `underlying.next`, read once when the helper was made.
    pub next: JsValue,
    pub func: JsValue,
    pub counter: f64,
    /// `take`: values still to pass; `drop`: values still to skip.
    pub remaining: f64,
    /// `flatMap`: the open inner iterator and its `next`.
    pub inner: Option<(JsValue, JsValue)>,
    /// `chunks` and `windows`: the values of the open chunk or window.
    pub buffer: Vec<JsValue>,
}

impl HelperData {
    pub(crate) fn trace(&self, t: &mut crate::gc::GcTracer<'_>) {
        for &v in [self.underlying, self.next, self.func].iter().chain(&self.buffer) {
            t.mark_value(v);
        }
        if let Some((iterator, next)) = self.inner {
            t.mark_value(iterator);
            t.mark_value(next);
        }
    }
}

/// Indices into `Realm::iterator_intrinsics`.
pub(super) const HELPER: usize = 0;
const WRAP: usize = 1;
const CTOR: usize = 2;

const LAZY: [HelperKind; 5] = [HelperKind::Map, HelperKind::Filter, HelperKind::Take, HelperKind::Drop, HelperKind::FlatMap];
const REDUCE: u8 = 0;
const TO_ARRAY: u8 = 1;
const FOR_EACH: u8 = 2;
const SOME: u8 = 3;
const EVERY: u8 = 4;
const FIND: u8 = 5;

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.iterator_proto;
    let ctor = vm.new_native_fn("Iterator", 0, construct, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    let key = vm.atoms.intern("Iterator");
    vm.define_value(vm.global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    methods(vm, ctor, &[("from", 1, from), ("concat", 0, concat)]);
    super::iterator_zip::install(vm, ctor);
    let accessors: [(Atom, &str, NativeCallback, NativeCallback); 2] = [
        (Atom::CONSTRUCTOR, "constructor", proto_get::<false>, proto_set::<false>),
        (Atom::SYM_TO_STRING_TAG, "[Symbol.toStringTag]", proto_get::<true>, proto_set::<true>),
    ];
    for (key, name, get, set) in accessors {
        let flags = PropFlags(PropFlags::CONFIGURABLE);
        let get = vm.new_native_fn(&format!("get {name}"), 0, get, false);
        vm.define_accessor(proto, key, get, true, flags);
        let set = vm.new_native_fn(&format!("set {name}"), 1, set, false);
        vm.define_accessor(proto, key, set, false, flags);
    }
    methods(vm, proto, &[
        ("map", 1, lazy::<0>), ("filter", 1, lazy::<1>), ("take", 1, lazy::<2>), ("drop", 1, lazy::<3>),
        ("flatMap", 1, lazy::<4>), ("reduce", 1, eager::<REDUCE>), ("toArray", 0, eager::<TO_ARRAY>),
        ("forEach", 1, eager::<FOR_EACH>), ("some", 1, eager::<SOME>), ("every", 1, eager::<EVERY>),
        ("find", 1, eager::<FIND>),
    ]);
    super::iterator_more::install(vm, proto);
    let dispose = vm.new_native_fn("[Symbol.dispose]", 0, dispose, false);
    vm.define_value(proto, Atom::SYM_DISPOSE, JsValue::from_obj(dispose), PropFlags::HIDDEN);
    let helper = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    methods(vm, helper, &[("next", 0, helper_next), ("return", 0, helper_return)]);
    let tag = vm.new_string("Iterator Helper");
    vm.define_value(helper, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let wrap = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    methods(vm, wrap, &[("next", 0, wrap_next), ("return", 0, wrap_return)]);
    vm.realm.iterator_intrinsics = [helper, wrap, ctor];
}

/// `Iterator()`: abstract, so only a subclass constructs.
fn construct(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() || nt.as_obj() == Some(cx.vm.realm.iterator_intrinsics[CTOR]) {
        return Err(cx.vm.type_error("Iterator is an abstract class and cannot be constructed directly"));
    }
    let proto = cx.prototype_for_new(nt, cx.vm.realm.iterator_proto)?;
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::Ordinary)))
}

/// `get Iterator.prototype.constructor` and `get Iterator.prototype[@@toStringTag]`.
fn proto_get<const TAG: bool>(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Ok(if TAG { cx.vm.new_string("Iterator") } else { JsValue::from_obj(cx.vm.realm.iterator_intrinsics[CTOR]) })
}

/// `SetterThatIgnoresPrototypeProperties`: a write through an object that
/// inherits the accessor makes an own data property there.
fn proto_set<const TAG: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let key = if TAG { Atom::SYM_TO_STRING_TAG } else { Atom::CONSTRUCTOR };
    let home = cx.vm.realm.iterator_proto;
    set_ignoring_prototype(cx, this, home, key, arg(args, 0))
}

pub(super) fn set_ignoring_prototype(cx: &mut JsContext<'_>, this: JsValue, home: ObjId, key: Atom, v: JsValue) -> JsResult<JsValue> {
    let Some(obj) = this.as_obj().filter(|o| *o != home) else {
        return Err(cx.vm.type_error("Cannot assign to this property of the prototype"));
    };
    let done = if cx.mop_get_own_prop(obj, key)?.is_none() {
        let desc = PropDesc { value: Some(v), writable: Some(true), enumerable: Some(true), configurable: Some(true), ..Default::default() };
        cx.mop_define_own_prop(obj, key, desc)?
    } else {
        cx.set_v(this, key, v)?
    };
    if done { Ok(JsValue::UNDEFINED) } else { Err(cx.vm.type_error("Cannot assign to read only property")) }
}

/// `IfAbruptCloseIterator`: a throw closes `iterator` and stays the error.
pub(super) fn guard<T>(cx: &mut JsContext<'_>, iterator: JsValue, outcome: JsResult<T>) -> JsResult<T> {
    if let Err(JsException::Thrown(error)) = &outcome {
        cx.root(*error);
        close(cx, iterator, true)?;
    }
    outcome
}

/// `GetIteratorFlattenable`: `v` is iterated when it has `@@iterator`, else
/// used as the iterator. The record stays rooted until the native returns.
pub(super) fn flattenable(cx: &mut JsContext<'_>, v: JsValue, strings: bool) -> JsResult<IteratorRecord> {
    if !(v.is_object() || strings && v.is_string()) {
        return Err(cx.vm.type_error("Value is not an iterator or an iterable object"));
    }
    let method = cx.get_v(v, Atom::SYM_ITERATOR)?;
    let iterator = if method.is_nullish() { v } else { cx.call(method, v, &[])? };
    if !iterator.is_object() {
        return Err(cx.vm.type_error("Iterator method must return an object"));
    }
    cx.root(iterator);
    let next = cx.get_v(iterator, Atom::NEXT)?;
    Ok(IteratorRecord { object: iterator, next: cx.root(next) })
}

pub(super) fn new_helper(cx: &mut JsContext<'_>, proto: usize, data: HelperData) -> JsValue {
    cx.vm.heap.note_alloc(std::mem::size_of::<HelperData>());
    let proto = cx.vm.realm.iterator_intrinsics[proto];
    JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::IteratorHelper(Box::new(data))))
}

/// `map`, `filter`, `take`, `drop` and `flatMap`: validates, reads `next`
/// once and returns a helper; nothing is pulled yet.
fn lazy<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if !this.is_object() {
        return Err(cx.vm.type_error("Iterator method called on a non-object"));
    }
    let (kind, mut func, mut remaining) = (LAZY[K], arg(args, 0), 0.0);
    if matches!(kind, HelperKind::Take | HelperKind::Drop) {
        let limit = cx.to_number(func);
        let limit = guard(cx, this, limit)?;
        if limit.is_nan() || limit <= -1.0 || (limit.is_finite() && limit > 9_007_199_254_740_991.0) {
            close(cx, this, true)?;
            return Err(cx.vm.range_error("Iterator limit must be a non-negative number"));
        }
        (func, remaining) = (JsValue::UNDEFINED, limit.trunc().abs());
    } else if !cx.vm.is_callable(func) {
        close(cx, this, true)?;
        return Err(cx.vm.type_error("Callback must be a function"));
    }
    let next = cx.get_v(this, Atom::NEXT)?;
    let data = HelperData { kind, state: HelperState::Start, underlying: this, next, func, counter: 0.0, remaining, inner: None, buffer: Vec::new() };
    Ok(new_helper(cx, HELPER, data))
}

fn helper(cx: &mut JsContext<'_>, this: JsValue, wrap: bool) -> JsResult<ObjId> {
    this.as_obj()
        .filter(|o| matches!(&cx.vm.heap.obj(*o).kind, ObjectKind::IteratorHelper(d) if (d.kind == HelperKind::Wrap) == wrap))
        .ok_or_else(|| cx.vm.type_error("Incompatible iterator helper receiver"))
}

pub(super) fn data(vm: &mut Vm, id: ObjId) -> &mut HelperData {
    match &mut vm.heap.obj_mut(id).kind {
        ObjectKind::IteratorHelper(data) => data,
        _ => unreachable!(),
    }
}

/// The brand and state checks of `next` and `return`: `None` for a helper
/// that has finished, a TypeError for one that is running.
fn resume(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<Option<(ObjId, HelperState)>> {
    let id = helper(cx, this, false)?;
    match data(cx.vm, id).state {
        HelperState::Running => Err(cx.vm.type_error("Iterator helper is already running")),
        HelperState::Done => Ok(None),
        state => Ok(Some((id, state))),
    }
}

fn helper_next(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let Some((id, _)) = resume(cx, this)? else { return Ok(result(cx.vm, JsValue::UNDEFINED, true)) };
    data(cx.vm, id).state = HelperState::Running;
    let stepped = step(cx, id);
    data(cx.vm, id).state = if matches!(stepped, Ok(Some(_))) { HelperState::Yielded } else { HelperState::Done };
    let value = stepped?;
    Ok(result(cx.vm, value.unwrap_or(JsValue::UNDEFINED), value.is_none()))
}

/// The next counter value of helper `id`.
fn count(cx: &mut JsContext<'_>, id: ObjId) -> JsValue {
    let helper = data(cx.vm, id);
    helper.counter += 1.0;
    JsValue::number(helper.counter - 1.0)
}

/// One step of helper `id`: its next value, or `None` when it is exhausted.
fn step(cx: &mut JsContext<'_>, id: ObjId) -> JsResult<Option<JsValue>> {
    let helper = data(cx.vm, id);
    let (kind, func) = (helper.kind, helper.func);
    let source = IteratorRecord { object: helper.underlying, next: helper.next };
    let mark = cx.root_mark();
    loop {
        cx.root_reset(mark);
        match kind {
            HelperKind::Take => {
                let helper = data(cx.vm, id);
                if helper.remaining == 0.0 {
                    close(cx, source.object, false)?;
                    return Ok(None);
                }
                // An infinite limit never counts down.
                helper.remaining -= 1.0;
                return source.step(cx);
            }
            HelperKind::Drop => {
                let helper = data(cx.vm, id);
                if helper.remaining == 0.0 {
                    return source.step(cx);
                }
                helper.remaining -= 1.0;
                if source.step(cx)?.is_none() {
                    return Ok(None);
                }
            }
            HelperKind::Chunks | HelperKind::Windows => return super::iterator_more::step_buffered(cx, id, source),
            HelperKind::Zip => return super::iterator_zip::step_zip(cx, id),
            HelperKind::Concat => {
                if let Some((iterator, next)) = data(cx.vm, id).inner {
                    match (IteratorRecord { object: iterator, next }).step(cx)? {
                        Some(v) => return Ok(Some(v)),
                        None => data(cx.vm, id).inner = None,
                    }
                    continue;
                }
                let at = count(cx, id).as_number().unwrap_or(0.0) as usize * 2;
                let pair = cx.vm.dense_elements(source.object.as_obj().unwrap()).and_then(|pairs| pairs.get(at..at + 2));
                let Some(&[method, iterable]) = pair else { return Ok(None) };
                let opened = IteratorRecord::from_method(cx, iterable, method)?;
                data(cx.vm, id).inner = Some((opened.object, opened.next));
            }
            HelperKind::FlatMap => {
                if let Some((iterator, next)) = data(cx.vm, id).inner {
                    let inner = IteratorRecord { object: iterator, next }.step(cx);
                    match guard(cx, source.object, inner)? {
                        Some(v) => return Ok(Some(v)),
                        None => data(cx.vm, id).inner = None,
                    }
                    continue;
                }
                let Some(v) = source.step(cx)? else { return Ok(None) };
                cx.root(v);
                let n = count(cx, id);
                let mapped = cx.call(func, JsValue::UNDEFINED, &[v, n]);
                let mapped = guard(cx, source.object, mapped)?;
                cx.root(mapped);
                let inner = flattenable(cx, mapped, false);
                let inner = guard(cx, source.object, inner)?;
                data(cx.vm, id).inner = Some((inner.object, inner.next));
            }
            _ => {
                let Some(v) = source.step(cx)? else { return Ok(None) };
                cx.root(v);
                let n = count(cx, id);
                let called = cx.call(func, JsValue::UNDEFINED, &[v, n]);
                let called = guard(cx, source.object, called)?;
                if kind == HelperKind::Map {
                    return Ok(Some(called));
                }
                if cx.vm.truthy(called) {
                    return Ok(Some(v));
                }
            }
        }
    }
}

/// `%IteratorHelperPrototype%.return()`: closes the open inner iterator,
/// then the underlying one, once.
fn helper_return(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if let Some((id, state)) = resume(cx, this)? {
        let helper = data(cx.vm, id);
        // A helper that never ran finishes before its iterator is closed.
        helper.state = if state == HelperState::Start { HelperState::Done } else { HelperState::Running };
        let (underlying, inner, concat) = (helper.underlying, helper.inner.take(), helper.kind == HelperKind::Concat);
        let mut closed = Ok(());
        if helper.kind == HelperKind::Zip {
            closed = super::iterator_zip::close_open(cx, id, closed);
        }
        if let Some((iterator, _)) = inner {
            closed = close(cx, iterator, false);
            if !concat {
                closed = guard(cx, underlying, closed);
            }
        }
        let closed = closed.and_then(|()| if concat || underlying.is_undefined() { Ok(()) } else { close(cx, underlying, false) });
        data(cx.vm, id).state = HelperState::Done;
        closed?;
    }
    Ok(result(cx.vm, JsValue::UNDEFINED, true))
}

/// `Iterator.concat(...iterables)`: every argument is checked and its
/// `@@iterator` read now; each is opened when the one before it is done.
fn concat(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pairs = cx.vm.new_array(Vec::new());
    let underlying = cx.root(JsValue::from_obj(pairs));
    for &item in args {
        if !item.is_object() {
            return Err(cx.vm.type_error("Iterator.concat takes iterable objects"));
        }
        let method = cx.get_v(item, Atom::SYM_ITERATOR)?;
        if !cx.vm.is_callable(method) {
            return Err(cx.vm.type_error("Iterator.concat takes iterable objects"));
        }
        cx.push_literal_item(pairs, method)?;
        cx.push_literal_item(pairs, item)?;
    }
    let data = HelperData {
        kind: HelperKind::Concat, state: HelperState::Start, underlying, next: JsValue::UNDEFINED,
        func: JsValue::UNDEFINED, counter: 0.0, remaining: 0.0, inner: None, buffer: Vec::new(),
    };
    Ok(new_helper(cx, HELPER, data))
}

/// `Iterator.from(v)`
fn from(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let record = flattenable(cx, arg(args, 0), true)?;
    let ctor = JsValue::from_obj(cx.vm.realm.iterator_intrinsics[CTOR]);
    if cx.ordinary_has_instance(ctor, record.object)? {
        return Ok(record.object);
    }
    let data = HelperData {
        kind: HelperKind::Wrap, state: HelperState::Start, underlying: record.object, next: record.next,
        func: JsValue::UNDEFINED, counter: 0.0, remaining: 0.0, inner: None, buffer: Vec::new(),
    };
    Ok(new_helper(cx, WRAP, data))
}

fn wrap_next(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = helper(cx, this, true)?;
    let wrapped = data(cx.vm, id);
    let (iterator, next) = (wrapped.underlying, wrapped.next);
    cx.call(next, iterator, &[])
}

fn wrap_return(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = helper(cx, this, true)?;
    let iterator = data(cx.vm, id).underlying;
    let method = cx.get_v(iterator, Atom::RETURN)?;
    if method.is_nullish() {
        return Ok(result(cx.vm, JsValue::UNDEFINED, true));
    }
    cx.call(method, iterator, &[])
}

/// `Iterator.prototype[@@dispose]()`: calls `this.return()` when present.
fn dispose(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let method = cx.get_v(this, Atom::RETURN)?;
    if !method.is_nullish() {
        cx.call(method, this, &[])?;
    }
    Ok(JsValue::UNDEFINED)
}

/// `reduce`, `toArray`, `forEach`, `some`, `every` and `find`: the callback
/// is checked before `next` is read, and an early exit closes the iterator.
fn eager<const K: u8>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if !this.is_object() {
        return Err(cx.vm.type_error("Iterator method called on a non-object"));
    }
    let func = arg(args, 0);
    if K != TO_ARRAY && !cx.vm.is_callable(func) {
        close(cx, this, true)?;
        return Err(cx.vm.type_error("Callback must be a function"));
    }
    let next = cx.get_v(this, Atom::NEXT)?;
    let source = IteratorRecord { object: this, next: cx.root(next) };
    let items = cx.vm.new_array(Vec::new());
    cx.root(JsValue::from_obj(items));
    let (mut accumulator, mut counter) = (arg(args, 1), 0.0);
    if K == REDUCE && args.len() < 2 {
        let Some(first) = source.step(cx)? else {
            return Err(cx.vm.type_error("Reduce of an empty iterator with no initial value"));
        };
        (accumulator, counter) = (first, 1.0);
    }
    let mark = cx.root_mark();
    loop {
        cx.root_reset(mark);
        cx.root(accumulator);
        let Some(v) = source.step(cx)? else { break };
        cx.root(v);
        if K == TO_ARRAY {
            cx.push_literal_item(items, v)?;
            continue;
        }
        let n = JsValue::number(counter);
        counter += 1.0;
        let called = if K == REDUCE { cx.call(func, JsValue::UNDEFINED, &[accumulator, v, n]) } else { cx.call(func, JsValue::UNDEFINED, &[v, n]) };
        let called = guard(cx, this, called)?;
        let truthy = cx.vm.truthy(called);
        let early = match K {
            REDUCE => { accumulator = called; None }
            SOME if truthy => Some(JsValue::TRUE),
            EVERY if !truthy => Some(JsValue::FALSE),
            FIND if truthy => Some(v),
            _ => None,
        };
        if let Some(found) = early {
            cx.root(called);
            close(cx, this, false)?;
            return Ok(found);
        }
    }
    Ok(match K {
        REDUCE => accumulator,
        TO_ARRAY => JsValue::from_obj(items),
        SOME => JsValue::FALSE,
        EVERY => JsValue::TRUE,
        _ => JsValue::UNDEFINED,
    })
}
