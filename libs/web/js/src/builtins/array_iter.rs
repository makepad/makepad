//! The callback and copy methods of `Array.prototype`: the iteration
//! family, `reduce`, the change-by-copy methods and `flat`/`flatMap`.

use super::array::{
    actual_index, append, callback, delete_index, has_index, new_rooted_array, set_index, sort, this_object, Out,
};
use super::array_fast::{dense_elem_if_present, fast_to_reversed, fast_with_value};
use super::{arg, relative_index};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::JsContext;

#[derive(Clone, Copy, PartialEq)]
enum Each {
    ForEach,
    Map,
    Filter,
    Some,
    Every,
    Find,
    FindIndex,
    FindLast,
    FindLastIndex,
}

/// `%TypedArray%.prototype`'s method `name`, when it is one of the callback
/// methods. A typed array has no holes to skip: these visit every index below
/// the length they started with, and one that a callback's `resize` or detach
/// took away reads `undefined` (ECMA-262 §23.2.3).
pub(super) fn dense(cx: &mut JsContext<'_>, name: &str, this: JsValue, args: &[JsValue]) -> Option<JsResult<JsValue>> {
    let mode = match name {
        "forEach" => Each::ForEach,
        "some" => Each::Some,
        "every" => Each::Every,
        "find" => Each::Find,
        "findIndex" => Each::FindIndex,
        "findLast" => Each::FindLast,
        "findLastIndex" => Each::FindLastIndex,
        "reduce" | "reduceRight" => return Some(fold(cx, this, args, name == "reduceRight", true)),
        _ => return None,
    };
    Some(each(cx, this, args, mode, true))
}

/// The shared loop of the callback methods: calls `f(element, index, array)`
/// for each element in order, and for each index when `dense`.
fn each(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], mode: Each, dense: bool) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    let f = callback(cx, arg(args, 0))?;
    let this_arg = arg(args, 1);
    let mut out = match mode {
        Each::Map => Some(Out::create(cx, o, len)?),
        Each::Filter => Some(Out::create(cx, o, 0)?),
        _ => None,
    };
    let backwards = matches!(mode, Each::FindLast | Each::FindLastIndex);
    let visits_holes = dense || backwards || matches!(mode, Each::Find | Each::FindIndex);
    for offset in 0..len {
        let i = if backwards { len - 1 - offset } else { offset };
        cx.vm.tick()?;
        let v = if let Some(v) = dense_elem_if_present(cx.vm, o, i) {
            v
        } else {
            if !visits_holes && !has_index(cx, o, i)? {
                if let (Each::Map, Some(out)) = (mode, out.as_mut()) {
                    out.push(cx, JsValue::HOLE)?;
                }
                continue;
            }
            cx.get_index(obj, i)?
        };
        let mark = cx.vm.temp_roots.len();
        cx.root(v);
        let idx_val = if i <= i32::MAX as usize { JsValue::from_i32(i as i32) } else { JsValue::number(i as f64) };
        let r = cx.call(f, this_arg, &[v, idx_val, obj])?;
        cx.vm.temp_roots.truncate(mark);
        let truthy = cx.vm.truthy(r);
        match (mode, out.as_mut()) {
            (Each::Map, Some(out)) => out.push(cx, r)?,
            (Each::Filter, Some(out)) if truthy => out.push(cx, v)?,
            (Each::Some, _) if truthy => return Ok(JsValue::TRUE),
            (Each::Every, _) if !truthy => return Ok(JsValue::FALSE),
            (Each::Find | Each::FindLast, _) if truthy => return Ok(v),
            (Each::FindIndex | Each::FindLastIndex, _) if truthy => return Ok(JsValue::number(i as f64)),
            _ => {}
        }
    }
    Ok(match (mode, out) {
        (_, Some(out)) => out.value(),
        (Each::Some, _) => JsValue::FALSE,
        (Each::Every, _) => JsValue::TRUE,
        (Each::FindIndex | Each::FindLastIndex, _) => JsValue::from_i32(-1),
        _ => JsValue::UNDEFINED,
    })
}

pub(super) fn for_each(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    each(cx, this, args, Each::ForEach, false)
}

pub(super) fn map(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    each(cx, this, args, Each::Map, false)
}

pub(super) fn filter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    each(cx, this, args, Each::Filter, false)
}

pub(super) fn some(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    each(cx, this, args, Each::Some, false)
}

pub(super) fn every(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    each(cx, this, args, Each::Every, false)
}

pub(super) fn find(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    each(cx, this, args, Each::Find, false)
}

pub(super) fn find_index(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    each(cx, this, args, Each::FindIndex, false)
}

fn fold(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], from_right: bool, dense: bool) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    let f = callback(cx, arg(args, 0))?;
    let mut order: Box<dyn Iterator<Item = usize>> = if from_right { Box::new((0..len).rev()) } else { Box::new(0..len) };
    let mut acc = if args.len() > 1 {
        args[1]
    } else {
        loop {
            cx.vm.tick()?;
            match order.next() {
                Some(i) => {
                    if let Some(v) = dense_elem_if_present(cx.vm, o, i) {
                        break v;
                    }
                    if dense || has_index(cx, o, i)? {
                        break cx.get_index(obj, i)?;
                    }
                }
                None => return Err(cx.vm.type_error("Reduce of empty array with no initial value")),
            }
        }
    };
    let mark = cx.vm.temp_roots.len();
    for i in order {
        cx.vm.tick()?;
        cx.vm.temp_roots.truncate(mark);
        cx.root(acc);
        let v = if let Some(v) = dense_elem_if_present(cx.vm, o, i) {
            v
        } else {
            if !dense && !has_index(cx, o, i)? {
                continue;
            }
            cx.get_index(obj, i)?
        };
        let idx_val = if i <= i32::MAX as usize { JsValue::from_i32(i as i32) } else { JsValue::number(i as f64) };
        acc = cx.call(f, JsValue::UNDEFINED, &[acc, v, idx_val, obj])?;
    }
    Ok(acc)
}

pub(super) fn reduce(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    fold(cx, this, args, false, false)
}

pub(super) fn reduce_right(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    fold(cx, this, args, true, false)
}

pub(super) fn find_last(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    each(cx,this,args,Each::FindLast, false)
}

pub(super) fn find_last_index(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    each(cx,this,args,Each::FindLastIndex, false)
}

/// `ArrayCreate(len)` for a copy of `len` elements: a RangeError past the
/// longest array, before any element is read; then the copy's bytes.
fn check_copy_length(cx: &mut JsContext<'_>, len: usize) -> JsResult<()> {
    if len > super::array::MAX_ARRAY_LENGTH { return Err(cx.vm.range_error("Invalid array length")); }
    cx.vm.check_alloc(len.saturating_mul(8))
}

/// The length of `obj` plus `extra`, checked as the length of a copy.
fn copy_length(cx: &mut JsContext<'_>, obj: JsValue, extra: usize) -> JsResult<usize> {
    let len = cx.length_of(obj)?;
    check_copy_length(cx,len.saturating_add(extra))?;
    Ok(len)
}

fn copy_elements(cx: &mut JsContext<'_>, source: JsValue, range: impl Iterator<Item=usize>, arr: ObjId) -> JsResult<()> {
    for i in range {
        cx.vm.tick()?;
        let v = cx.get_index(source,i)?;
        append(cx.vm,arr,v);
    }
    Ok(())
}

pub(super) fn to_reversed(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    let len = copy_length(cx, obj, 0)?;
    if let Some(fast) = fast_to_reversed(cx, o, len)? {
        return Ok(fast);
    }
    let arr = new_rooted_array(cx);
    copy_elements(cx, obj, (0..len).rev(), arr)?;
    Ok(JsValue::from_obj(arr))
}

pub(super) fn to_sorted(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let compare = arg(args,0);
    if !compare.is_undefined() && !cx.vm.is_callable(compare) { return Err(cx.vm.type_error("Invalid comparison function")); }
    let (_,obj) = this_object(cx,this)?;
    let len = copy_length(cx,obj,0)?;
    let arr = new_rooted_array(cx);
    copy_elements(cx,obj,0..len,arr)?;
    sort(cx,JsValue::from_obj(arr),args)
}

pub(super) fn with_value(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    check_copy_length(cx, len)?;
    let Some(i) = actual_index(cx, arg(args, 0), len)? else { return Err(cx.vm.range_error("Array index out of range")); };
    if let Some(fast) = fast_with_value(cx, o, len, i, arg(args, 1))? {
        return Ok(fast);
    }
    let arr = new_rooted_array(cx);
    copy_elements(cx, obj, 0..i, arr)?;
    append(cx.vm, arr, arg(args, 1));
    copy_elements(cx, obj, i + 1..len, arr)?;
    Ok(JsValue::from_obj(arr))
}

pub(super) fn to_spliced(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_,obj) = this_object(cx,this)?;
    let len = cx.length_of(obj)?;
    let i = relative_index(cx,arg(args,0),len,0)?;
    let remove = match args.len() {
        0 => 0, 1 => len-i, _ => (cx.to_integer(args[1])? as usize).min(len-i),
    };
    let inserted = args.len().saturating_sub(2);
    if (len-remove).saturating_add(inserted) > 9_007_199_254_740_991 { return Err(cx.vm.type_error("The array-like would be longer than 2^53 - 1")); }
    check_copy_length(cx,len-remove+inserted)?;
    let arr = new_rooted_array(cx);
    copy_elements(cx,obj,0..i,arr)?;
    for &v in args.get(2..).unwrap_or(&[]) { cx.vm.tick()?; append(cx.vm,arr,v); }
    copy_elements(cx,obj,i+remove..len,arr)?;
    Ok(JsValue::from_obj(arr))
}

fn flatten(cx: &mut JsContext<'_>, o: ObjId, obj: JsValue, len: usize, depth: usize, mapper: Option<(JsValue,JsValue)>) -> JsResult<JsValue> {
    let mut out = Out::create(cx, o, 0)?;
    let mut stack = vec![(obj,len,0usize,depth,cx.root_mark())];
    while let Some(&mut (source,len,ref mut i,depth,mark)) = stack.last_mut() {
        cx.vm.tick()?;
        if *i == len {
            cx.root_reset(mark);
            stack.pop();
            continue;
        }
        let n = *i;
        *i += 1;
        if !has_index(cx,source.as_obj().unwrap(),n)? { continue; }
        let mut v = cx.get_index(source,n)?;
        if stack.len() == 1 {
            if let Some((f,receiver)) = mapper { v = cx.call(f,receiver,&[v,JsValue::number(n as f64),source])?; }
        }
        if depth > 0 && cx.mop_is_array(v)? {
            cx.vm.check_alloc((stack.len()+1).saturating_mul(std::mem::size_of_val(&stack[0])))?;
            let mark = cx.root_mark();
            cx.root(v);
            let len = cx.length_of(v)?;
            stack.push((v,len,0,depth-1,mark));
        } else if out.species { out.push(cx, v)?; } else { cx.vm.push_literal_item(out.obj, v)?; }
    }
    Ok(out.value())
}

pub(super) fn flat(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o,obj) = this_object(cx,this)?;
    let len = cx.length_of(obj)?;
    let d = arg(args,0);
    let depth = if d.is_undefined() {1} else {cx.to_integer(d)? as usize};
    flatten(cx,o,obj,len,depth,None)
}

pub(super) fn flat_map(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o,obj) = this_object(cx,this)?;
    let len = cx.length_of(obj)?;
    let f = callback(cx,arg(args,0))?;
    flatten(cx,o,obj,len,1,Some((f,arg(args,1))))
}

/// A stable merge sort whose comparison may throw.
pub(super) fn merge_sort(
    cx: &mut JsContext<'_>,
    items: &mut Vec<JsValue>,
    less: &mut dyn FnMut(&mut JsContext<'_>, JsValue, JsValue) -> JsResult<bool>,
) -> JsResult<()> {
    let n = items.len();
    let mut buf = items.clone();
    let mut width = 1;
    while width < n {
        let mut start = 0;
        while start < n {
            let mid = (start + width).min(n);
            let end = (start + 2 * width).min(n);
            let (mut i, mut j, mut k) = (start, mid, start);
            while i < mid && j < end {
                cx.vm.tick()?;
                if less(cx, items[j], items[i])? {
                    buf[k] = items[j];
                    j += 1;
                } else {
                    buf[k] = items[i];
                    i += 1;
                }
                k += 1;
            }
            buf[k..k + mid - i].copy_from_slice(&items[i..mid]);
            k += mid - i;
            buf[k..k + end - j].copy_from_slice(&items[j..end]);
            start = end;
        }
        std::mem::swap(items, &mut buf);
        width *= 2;
    }
    Ok(())
}

pub(super) fn at(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    match actual_index(cx, arg(args, 0), len)? {
        Some(i) => cx.get_index(obj, i),
        None => Ok(JsValue::UNDEFINED),
    }
}

pub(super) fn copy_within(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    let target = relative_index(cx, arg(args, 0), len, 0)?;
    let start = relative_index(cx, arg(args, 1), len, 0)?;
    let end = relative_index(cx, arg(args, 2), len, len)?;
    let count = end.saturating_sub(start).min(len - target);
    for j in 0..count {
        cx.vm.tick()?;
        let i = if target > start && target < start + count { count - 1 - j } else { j };
        if has_index(cx, o, start + i)? {
            let v = cx.get_index(obj, start + i)?;
            set_index(cx, obj, target + i, v)?;
        } else {
            delete_index(cx, o, target + i)?;
        }
    }
    Ok(obj)
}
