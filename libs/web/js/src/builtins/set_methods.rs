//! The set methods of `Set.prototype` (ECMA-262 §24.2.4): `union`,
//! `intersection`, `difference`, `symmetricDifference`, `isSubsetOf`,
//! `isSupersetOf` and `isDisjointFrom`.
//!
//! The argument is any set-like object, read through its `size`, `has` and
//! `keys`. Each method takes the specification's size-based branch: it walks
//! `this` and asks `other.has` when `this` is the smaller, and walks
//! `other.keys()` otherwise.

use super::collections::{canonical, data, data_mut, new_set, table_delete, table_has, table_insert};
use super::iterator::{self, IteratorRecord};
use super::{arg, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::ObjectKind;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm, proto: ObjId) {
    methods(
        vm,
        proto,
        &[
            ("union", 1, union),
            ("intersection", 1, intersection),
            ("difference", 1, difference),
            ("symmetricDifference", 1, symmetric_difference),
            ("isSubsetOf", 1, is_subset_of),
            ("isSupersetOf", 1, is_superset_of),
            ("isDisjointFrom", 1, is_disjoint_from),
        ],
    );
}

/// What `GetSetRecord` reads from a set-like object.
struct SetRecord {
    obj: JsValue,
    size: f64,
    has: JsValue,
    keys: JsValue,
}

/// `GetSetRecord(other)`. The two methods stay rooted for the native call.
fn get_set_record(cx: &mut JsContext<'_>, other: JsValue) -> JsResult<SetRecord> {
    if !other.is_object() {
        return Err(cx.vm.type_error("The argument must be a set-like object"));
    }
    let raw = cx.get_v(other, Atom::SIZE)?;
    let size = cx.to_number(raw)?;
    if size.is_nan() {
        return Err(cx.vm.type_error("The size of the argument is not a number"));
    }
    let size = size.trunc();
    if size < 0.0 {
        return Err(cx.vm.range_error("The size of the argument is negative"));
    }
    let has = cx.get_named(other, "has")?;
    if !cx.vm.is_callable(has) {
        return Err(cx.vm.type_error("The 'has' of the argument is not a function"));
    }
    cx.root(has);
    let keys = cx.get_named(other, "keys")?;
    if !cx.vm.is_callable(keys) {
        return Err(cx.vm.type_error("The 'keys' of the argument is not a function"));
    }
    cx.root(keys);
    Ok(SetRecord { obj: other, size, has, keys })
}

/// `this` as a Set, and the argument's record.
fn operands(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<(ObjId, SetRecord)> {
    let set = this.as_obj().filter(|o| matches!(cx.vm.heap.obj(*o).kind, ObjectKind::Set(_)));
    let Some(set) = set else { return Err(cx.vm.type_error("Incompatible collection receiver")) };
    Ok((set, get_set_record(cx, arg(args, 0))?))
}

/// Whether `this` has at most as many elements as `other` says it has.
fn this_is_smaller(cx: &JsContext<'_>, set: ObjId, other: &SetRecord) -> bool {
    data(cx.vm, set).size as f64 <= other.size
}

/// `other.has(value)`
fn other_has(cx: &mut JsContext<'_>, other: &SetRecord, value: JsValue) -> JsResult<bool> {
    let r = cx.call(other.has, other.obj, &[value])?;
    Ok(cx.vm.truthy(r))
}

/// Calls `visit` for each element of `set` in order until it returns false;
/// true when it never did. The bound is read again after every call, so
/// elements added meanwhile are visited, and the entries are pinned, so a
/// collection during a call does not compact them under the index.
fn each_element(
    cx: &mut JsContext<'_>, set: ObjId, mut visit: impl FnMut(&mut JsContext<'_>, JsValue) -> JsResult<bool>,
) -> JsResult<bool> {
    data_mut(cx.vm, set).active_for_each += 1;
    let walked = (|| {
        let mut index = 0;
        while let Some(&entry) = data(cx.vm, set).entries.get(index) {
            cx.vm.tick()?;
            index += 1;
            if let Some((element, _)) = entry {
                if !visit(cx, element)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    })();
    data_mut(cx.vm, set).active_for_each -= 1;
    walked
}

/// Calls `visit` for each canonical key of `iter` until it returns false,
/// which closes the iterator; true when it never did.
fn each_key(
    cx: &mut JsContext<'_>, iter: IteratorRecord, mut visit: impl FnMut(&mut JsContext<'_>, JsValue) -> JsResult<bool>,
) -> JsResult<bool> {
    while let Some(next) = iter.step(cx)? {
        if !visit(cx, canonical(next))? {
            iterator::close(cx, iter.object, false)?;
            return Ok(false);
        }
    }
    Ok(true)
}

/// `other.keys()` as an iterator, rooted for the native call.
fn keys_of(cx: &mut JsContext<'_>, other: &SetRecord) -> JsResult<IteratorRecord> {
    IteratorRecord::from_method(cx, other.obj, other.keys)
}

/// A new Set with the elements of `set`, rooted for the native call.
fn copy(cx: &mut JsContext<'_>, set: ObjId) -> JsResult<ObjId> {
    let out = new_set(cx);
    let mut index = 0;
    while let Some(&entry) = data(cx.vm, set).entries.get(index) {
        cx.vm.tick()?;
        index += 1;
        if let Some((element, _)) = entry {
            table_insert(cx.vm, out, element, element);
        }
    }
    Ok(out)
}

fn union(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (set, other) = operands(cx, this, args)?;
    let keys = keys_of(cx, &other)?;
    let out = copy(cx, set)?;
    each_key(cx, keys, |cx, key| {
        table_insert(cx.vm, out, key, key);
        Ok(true)
    })?;
    Ok(JsValue::from_obj(out))
}

fn intersection(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (set, other) = operands(cx, this, args)?;
    let out = new_set(cx);
    if this_is_smaller(cx, set, &other) {
        each_element(cx, set, |cx, element| {
            if other_has(cx, &other, element)? {
                table_insert(cx.vm, out, element, element);
            }
            Ok(true)
        })?;
    } else {
        let keys = keys_of(cx, &other)?;
        each_key(cx, keys, |cx, key| {
            if table_has(cx.vm, set, key) {
                table_insert(cx.vm, out, key, key);
            }
            Ok(true)
        })?;
    }
    Ok(JsValue::from_obj(out))
}

fn difference(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (set, other) = operands(cx, this, args)?;
    let out = copy(cx, set)?;
    if this_is_smaller(cx, set, &other) {
        // The specification walks the copy, not the live set.
        each_element(cx, out, |cx, element| {
            if other_has(cx, &other, element)? {
                table_delete(cx.vm, out, element);
            }
            Ok(true)
        })?;
    } else {
        let keys = keys_of(cx, &other)?;
        each_key(cx, keys, |cx, key| {
            table_delete(cx.vm, out, key);
            Ok(true)
        })?;
    }
    Ok(JsValue::from_obj(out))
}

fn symmetric_difference(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (set, other) = operands(cx, this, args)?;
    let keys = keys_of(cx, &other)?;
    let out = copy(cx, set)?;
    each_key(cx, keys, |cx, key| {
        if table_has(cx.vm, set, key) {
            table_delete(cx.vm, out, key);
        } else {
            table_insert(cx.vm, out, key, key);
        }
        Ok(true)
    })?;
    Ok(JsValue::from_obj(out))
}

fn is_subset_of(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (set, other) = operands(cx, this, args)?;
    if !this_is_smaller(cx, set, &other) {
        return Ok(JsValue::FALSE);
    }
    let all = each_element(cx, set, |cx, element| other_has(cx, &other, element))?;
    Ok(JsValue::from_bool(all))
}

fn is_superset_of(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (set, other) = operands(cx, this, args)?;
    if (data(cx.vm, set).size as f64) < other.size {
        return Ok(JsValue::FALSE);
    }
    let keys = keys_of(cx, &other)?;
    let all = each_key(cx, keys, |cx, key| Ok(table_has(cx.vm, set, key)))?;
    Ok(JsValue::from_bool(all))
}

fn is_disjoint_from(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (set, other) = operands(cx, this, args)?;
    let disjoint = if this_is_smaller(cx, set, &other) {
        each_element(cx, set, |cx, element| Ok(!other_has(cx, &other, element)?))?
    } else {
        let keys = keys_of(cx, &other)?;
        each_key(cx, keys, |cx, key| Ok(!table_has(cx.vm, set, key)))?
    };
    Ok(JsValue::from_bool(disjoint))
}
