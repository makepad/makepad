//! `Iterator.zip` and `Iterator.zipKeyed` (the joint iteration proposal):
//! one helper steps several iterators together and hands out an Array, or
//! a prototype-less object, of their values.
//!
//! The helper's `buffer` holds, for `remaining` iterators, the iterators,
//! then their `next` methods, then their padding. An iterator that is done
//! or that threw leaves the open set: its slot becomes `undefined`. Cost
//! per step: one `next` call per open iterator and one result object.

use super::iterator::{close, IteratorRecord};
use super::iterator_helpers::{data, flattenable, new_helper, HelperData, HelperKind, HelperState, HELPER};
use super::{arg, methods};
use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::object::ObjectKind;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

const SHORTEST: f64 = 0.0;
const LONGEST: f64 = 1.0;
const STRICT: f64 = 2.0;

pub(super) fn install(vm: &mut Vm, ctor: ObjId) {
    methods(vm, ctor, &[("zip", 1, zip::<false>), ("zipKeyed", 1, zip::<true>)]);
}

/// `IteratorCloseAll`: closes `open` last to first. A throw in `outcome`
/// stays the error; else the first close that throws becomes it.
fn close_all<T>(cx: &mut JsContext<'_>, open: &[JsValue], mut outcome: JsResult<T>) -> JsResult<T> {
    for &iterator in open.iter().rev() {
        if let Err(JsException::Thrown(error)) = &outcome {
            cx.root(*error);
        }
        let throwing = outcome.is_err();
        if let Err(error) = close(cx, iterator, throwing) {
            if throwing {
                return Err(error);
            }
            outcome = Err(error);
        }
    }
    outcome
}

/// `IfAbruptCloseIterators`: a throw closes `open` and stays the error.
fn guard_all<T>(cx: &mut JsContext<'_>, open: &[JsValue], outcome: JsResult<T>) -> JsResult<T> {
    if outcome.is_err() { close_all(cx, open, outcome) } else { outcome }
}

/// The `mode` and, for `"longest"`, the `padding` of the options: neither
/// is coerced.
fn options(cx: &mut JsContext<'_>, options: JsValue) -> JsResult<(f64, JsValue)> {
    if options.is_undefined() {
        return Ok((SHORTEST, JsValue::UNDEFINED));
    }
    if !options.is_object() {
        return Err(cx.vm.type_error("The options must be an object"));
    }
    let key = cx.vm.atoms.intern("mode");
    let mode = cx.get_v(options, key)?;
    let name = mode.as_str_id().map(|s| cx.vm.heap.str(s).clone());
    let mode = match name.as_deref() {
        None if mode.is_undefined() => SHORTEST,
        Some("shortest") => SHORTEST,
        Some("longest") => LONGEST,
        Some("strict") => STRICT,
        _ => return Err(cx.vm.type_error("mode must be \"shortest\", \"longest\" or \"strict\"")),
    };
    if mode != LONGEST {
        return Ok((mode, JsValue::UNDEFINED));
    }
    let key = cx.vm.atoms.intern("padding");
    let padding = cx.get_v(options, key)?;
    if !padding.is_undefined() && !padding.is_object() {
        return Err(cx.vm.type_error("padding must be an object"));
    }
    Ok((mode, cx.root(padding)))
}

/// `Iterator.zip(iterables, options)` and `Iterator.zipKeyed(iterables,
/// options)`: every iterator is opened now, and all that are open are
/// closed when one cannot be.
fn zip<const KEYED: bool>(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let iterables = arg(args, 0);
    let Some(from) = iterables.as_obj() else {
        return Err(cx.vm.type_error("Iterator.zip takes an object of iterables"));
    };
    let (mode, padding_from) = options(cx, arg(args, 1))?;
    let (mut iterators, mut nexts, mut padding, mut keys) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    if KEYED {
        let all = cx.mop_own_keys(from)?;
        cx.root_atoms(&all);
        for key in all {
            cx.vm.tick()?;
            let own = cx.mop_get_own_prop(from, key);
            if !guard_all(cx, &iterators, own)?.is_some_and(|d| d.enumerable == Some(true)) {
                continue;
            }
            let value = cx.get_prop(from, key, iterables);
            let value = guard_all(cx, &iterators, value)?;
            if value.is_undefined() {
                continue;
            }
            cx.root(value);
            let opened = flattenable(cx, value, false);
            let opened = guard_all(cx, &iterators, opened)?;
            keys.push(key);
            iterators.push(opened.object);
            nexts.push(opened.next);
        }
    } else {
        let method = cx.get_v(iterables, Atom::SYM_ITERATOR)?;
        let input = IteratorRecord::from_method(cx, iterables, method)?;
        loop {
            let next = input.step(cx);
            let Some(value) = guard_all(cx, &iterators, next)? else { break };
            cx.root(value);
            let opened = flattenable(cx, value, false);
            if opened.is_err() {
                iterators.insert(0, input.object);
            }
            let opened = guard_all(cx, &iterators, opened)?;
            iterators.push(opened.object);
            nexts.push(opened.next);
        }
    }
    if padding_from.is_undefined() {
        padding.resize(iterators.len(), JsValue::UNDEFINED);
    } else if KEYED {
        for &key in &keys {
            let value = cx.get_v(padding_from, key);
            let value = guard_all(cx, &iterators, value)?;
            padding.push(cx.root(value));
        }
    } else {
        let source = cx.get_v(padding_from, Atom::SYM_ITERATOR);
        let source = source.and_then(|method| IteratorRecord::from_method(cx, padding_from, method));
        let source = guard_all(cx, &iterators, source)?;
        let mut open = true;
        for _ in 0..iterators.len() {
            let mut value = JsValue::UNDEFINED;
            if open {
                let next = source.step(cx);
                match guard_all(cx, &iterators, next)? {
                    Some(v) => value = cx.root(v),
                    None => open = false,
                }
            }
            padding.push(value);
        }
        if open {
            let closed = close(cx, source.object, false);
            guard_all(cx, &iterators, closed)?;
        }
    }
    let mut names = JsValue::UNDEFINED;
    if KEYED {
        let list = keys.iter().map(|&key| cx.vm.atom_to_value(key)).collect();
        let list = cx.vm.new_array(list);
        names = cx.root(JsValue::from_obj(list));
    }
    let count = iterators.len();
    iterators.extend(nexts);
    iterators.extend(padding);
    cx.vm.check_alloc(iterators.len().saturating_mul(8))?;
    let data = HelperData {
        kind: HelperKind::Zip,
        state: HelperState::Start,
        underlying: JsValue::UNDEFINED,
        next: JsValue::UNDEFINED,
        func: names,
        counter: mode,
        remaining: count as f64,
        inner: None,
        buffer: iterators,
    };
    Ok(new_helper(cx, HELPER, data))
}

/// Closes the iterators of zip helper `id` that are still open.
pub(super) fn close_open<T>(cx: &mut JsContext<'_>, id: ObjId, outcome: JsResult<T>) -> JsResult<T> {
    let helper = data(cx.vm, id);
    let open: Vec<JsValue> = helper.buffer[..helper.remaining as usize].iter().copied().filter(|v| !v.is_undefined()).collect();
    close_all(cx, &open, outcome)
}

/// `IteratorStep`: whether the iterator is done; its value is not read.
fn done(cx: &mut JsContext<'_>, iterator: JsValue, next: JsValue) -> JsResult<bool> {
    let item = cx.call(next, iterator, &[])?;
    if !item.is_object() {
        return Err(cx.vm.type_error("Iterator result must be an object"));
    }
    let done = cx.get_v(item, Atom::DONE)?;
    Ok(cx.vm.truthy(done))
}

/// One step of a zip helper: a value from each open iterator. The first
/// that is done ends a `"shortest"` zip, must come with all others done
/// in a `"strict"` one, and is padded from then on in a `"longest"` one.
pub(super) fn step_zip(cx: &mut JsContext<'_>, id: ObjId) -> JsResult<Option<JsValue>> {
    let helper = data(cx.vm, id);
    let (count, mode, names) = (helper.remaining as usize, helper.counter, helper.func);
    if count == 0 {
        return Ok(None);
    }
    let mut results = Vec::with_capacity(count);
    for i in 0..count {
        cx.vm.tick()?;
        let buffer = &data(cx.vm, id).buffer;
        let (iterator, next, pad) = (buffer[i], buffer[count + i], buffer[2 * count + i]);
        if iterator.is_undefined() {
            results.push(pad);
            continue;
        }
        let stepped = IteratorRecord { object: iterator, next }.step(cx);
        if let Ok(Some(value)) = stepped {
            results.push(cx.root(value));
            continue;
        }
        data(cx.vm, id).buffer[i] = JsValue::UNDEFINED;
        if stepped.is_err() || mode == SHORTEST {
            return close_open(cx, id, stepped);
        }
        if mode == LONGEST {
            if data(cx.vm, id).buffer[..count].iter().all(|v| v.is_undefined()) {
                return Ok(None);
            }
            results.push(pad);
            continue;
        }
        let uneven = "Iterators of a strict zip must have the same length";
        if i != 0 {
            let error = Err(cx.vm.type_error(uneven));
            return close_open(cx, id, error);
        }
        for k in 1..count {
            let buffer = &data(cx.vm, id).buffer;
            let (iterator, next) = (buffer[k], buffer[count + k]);
            let other = done(cx, iterator, next);
            if !matches!(other, Ok(false)) {
                data(cx.vm, id).buffer[k] = JsValue::UNDEFINED;
            }
            match other {
                Ok(true) => {}
                Ok(false) => {
                    let error = Err(cx.vm.type_error(uneven));
                    return close_open(cx, id, error);
                }
                Err(error) => return close_open(cx, id, Err(error)),
            }
        }
        return Ok(None);
    }
    let Some(names) = names.as_obj() else {
        return Ok(Some(JsValue::from_obj(cx.vm.new_array(results))));
    };
    let object = cx.vm.alloc_object(None, ObjectKind::Ordinary);
    cx.root(JsValue::from_obj(object));
    let names = cx.vm.dense_elements(names).cloned().unwrap_or_default();
    for (name, value) in names.into_iter().zip(results) {
        let key = cx.to_property_key(name)?;
        cx.vm.define_value(object, key, value, crate::object::PropFlags::DEFAULT);
    }
    Ok(Some(JsValue::from_obj(object)))
}
