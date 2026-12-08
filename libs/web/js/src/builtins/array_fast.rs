//! Spec-exact dense fast paths for `Array.prototype` methods (`Slice 5`).
//!
//! Every fast path verifies the exact ECMA-262 preconditions (no Proxy/deferred-ns
//! in prototype chain, non-dictionary dense backing store matching `len`, no holes
//! where prototype lookup or accessors could be observable) and falls back cleanly
//! to the generic property-protocol implementation on any deopt.

use crate::error::JsResult;
use crate::js_string::{format_i32_buf, write_number_to_buf};
use crate::object::ObjectKind;
use crate::value::{JsValue, ObjId, StrId};
use crate::vm::{JsContext, Vm};
use std::rc::Rc;

/// O(1) dense read for `arr[i]` that proves BOTH `HasProperty(arr, i)` AND gets its value.
/// Returns `None` if `arr` is not an Array, is dictionary/sparse, `i >= elements.len()`, or slot is HOLE.
#[inline]
pub(crate) fn dense_elem_if_present(vm: &Vm, o: ObjId, i: usize) -> Option<JsValue> {
    if let ObjectKind::Array { elements, .. } = &vm.heap.obj(o).kind {
        let v = *elements.get(i)?;
        if !v.is_hole() {
            return Some(v);
        }
    }
    None
}

/// True when `o` is a plain dense Array of exact length `expected_len` with no
/// holes and no Proxy / deferred module namespace on its prototype chain.
#[inline]
pub(super) fn is_dense_packed(vm: &Vm, o: ObjId, expected_len: usize) -> bool {
    if vm.has_proxy_in_chain(o) {
        return false;
    }
    match &vm.heap.obj(o).kind {
        ObjectKind::Array { elements, len, .. } => {
            *len as usize == expected_len && elements.len() == expected_len && !elements.iter().any(|v| v.is_hole())
        }
        _ => false,
    }
}

pub(super) enum ScanResult {
    Done(JsValue),
    SlowFrom(usize),
}

const SCAN_CHUNK: usize = 4096;

/// Dense fast path for `Array.prototype.indexOf`. On encountering a hole (or a
/// non-dense / proxied array), returns `ScanResult::SlowFrom(i)` so the caller
/// resumes with exact `has_index` + `get_index` semantics.
pub(super) fn fast_index_of(
    cx: &mut JsContext<'_>,
    o: ObjId,
    len: usize,
    start: usize,
    target: JsValue,
) -> JsResult<ScanResult> {
    if cx.vm.has_proxy_in_chain(o) {
        return Ok(ScanResult::SlowFrom(start));
    }
    let dense = matches!(
        &cx.vm.heap.obj(o).kind,
        ObjectKind::Array { elements, len: al, .. } if *al as usize == len && elements.len() == len
    );
    if !dense {
        return Ok(ScanResult::SlowFrom(start));
    }
    let mut pos = start;
    while pos < len {
        let end = (pos + SCAN_CHUNK).min(len);
        let found = {
            let ObjectKind::Array { elements, .. } = &cx.vm.heap.obj(o).kind else { unreachable!() };
            let mut hit = None;
            for (offset, &v) in elements[pos..end].iter().enumerate() {
                if v.is_hole() {
                    hit = Some(Err(pos + offset));
                    break;
                }
                if cx.vm.strict_equals(v, target) {
                    hit = Some(Ok(pos + offset));
                    break;
                }
            }
            hit
        };
        let scanned = match found {
            Some(Ok(idx)) => {
                cx.vm.charge_fuel(((idx - pos) / 64 + 1) as u64)?;
                return Ok(ScanResult::Done(JsValue::number(idx as f64)));
            }
            Some(Err(hole_idx)) => {
                cx.vm.charge_fuel(((hole_idx - pos) / 64 + 1) as u64)?;
                return Ok(ScanResult::SlowFrom(hole_idx));
            }
            None => end - pos,
        };
        cx.vm.charge_fuel((scanned / 64 + 1) as u64)?;
        pos = end;
    }
    Ok(ScanResult::Done(JsValue::from_i32(-1)))
}

/// Dense fast path for `Array.prototype.lastIndexOf`.
pub(super) fn fast_last_index_of(
    cx: &mut JsContext<'_>,
    o: ObjId,
    len: usize,
    from: usize,
    target: JsValue,
) -> JsResult<ScanResult> {
    if cx.vm.has_proxy_in_chain(o) {
        return Ok(ScanResult::SlowFrom(from));
    }
    let dense = matches!(
        &cx.vm.heap.obj(o).kind,
        ObjectKind::Array { elements, len: al, .. } if *al as usize == len && elements.len() == len
    );
    if !dense {
        return Ok(ScanResult::SlowFrom(from));
    }
    let mut hi = from + 1; // exclusive upper bound
    while hi > 0 {
        let lo = hi.saturating_sub(SCAN_CHUNK);
        let found = {
            let ObjectKind::Array { elements, .. } = &cx.vm.heap.obj(o).kind else { unreachable!() };
            let mut hit = None;
            for idx in (lo..hi).rev() {
                let v = elements[idx];
                if v.is_hole() {
                    hit = Some(Err(idx));
                    break;
                }
                if cx.vm.strict_equals(v, target) {
                    hit = Some(Ok(idx));
                    break;
                }
            }
            hit
        };
        let scanned = match found {
            Some(Ok(idx)) => {
                cx.vm.charge_fuel(((hi - idx) / 64 + 1) as u64)?;
                return Ok(ScanResult::Done(JsValue::number(idx as f64)));
            }
            Some(Err(hole_idx)) => {
                cx.vm.charge_fuel(((hi - hole_idx) / 64 + 1) as u64)?;
                return Ok(ScanResult::SlowFrom(hole_idx));
            }
            None => hi - lo,
        };
        cx.vm.charge_fuel((scanned / 64 + 1) as u64)?;
        hi = lo;
    }
    Ok(ScanResult::Done(JsValue::from_i32(-1)))
}

/// Dense fast path for `Array.prototype.includes` (`SameValueZero`).
pub(super) fn fast_includes(
    cx: &mut JsContext<'_>,
    o: ObjId,
    len: usize,
    start: usize,
    target: JsValue,
) -> JsResult<ScanResult> {
    if cx.vm.has_proxy_in_chain(o) {
        return Ok(ScanResult::SlowFrom(start));
    }
    let dense = matches!(
        &cx.vm.heap.obj(o).kind,
        ObjectKind::Array { elements, len: al, .. } if *al as usize == len && elements.len() == len
    );
    if !dense {
        return Ok(ScanResult::SlowFrom(start));
    }
    let mut pos = start;
    while pos < len {
        let end = (pos + SCAN_CHUNK).min(len);
        let found = {
            let ObjectKind::Array { elements, .. } = &cx.vm.heap.obj(o).kind else { unreachable!() };
            let mut hit = None;
            for (offset, &v) in elements[pos..end].iter().enumerate() {
                if v.is_hole() {
                    hit = Some(Err(pos + offset));
                    break;
                }
                if cx.vm.same_value_zero(v, target) {
                    hit = Some(Ok(pos + offset));
                    break;
                }
            }
            hit
        };
        let scanned = match found {
            Some(Ok(idx)) => {
                cx.vm.charge_fuel(((idx - pos) / 64 + 1) as u64)?;
                return Ok(ScanResult::Done(JsValue::TRUE));
            }
            Some(Err(hole_idx)) => {
                cx.vm.charge_fuel(((hole_idx - pos) / 64 + 1) as u64)?;
                return Ok(ScanResult::SlowFrom(hole_idx));
            }
            None => end - pos,
        };
        cx.vm.charge_fuel((scanned / 64 + 1) as u64)?;
        pos = end;
    }
    Ok(ScanResult::Done(JsValue::FALSE))
}

/// Dense fast path for `Array.prototype.fill`.
pub(super) fn fast_fill(
    cx: &mut JsContext<'_>,
    o: ObjId,
    len: usize,
    start: usize,
    end: usize,
    val: JsValue,
) -> JsResult<bool> {
    if start >= end {
        return Ok(true);
    }
    if cx.vm.has_proxy_in_chain(o) {
        return Ok(false);
    }
    let obj_ref = cx.vm.heap.obj(o);
    if obj_ref.is_proto() || cx.vm.heap.shapes.is_dictionary(obj_ref.shape()) {
        return Ok(false);
    }
    let extensible = obj_ref.extensible();
    let has_hole = match &obj_ref.kind {
        ObjectKind::Array { elements, len: al, .. } if *al as usize == len && elements.len() == len && end <= len => {
            elements[start..end].iter().any(|v| v.is_hole())
        }
        _ => return Ok(false),
    };
    if has_hole && (!extensible || cx.vm.proto_guards_index(o, start, end)) {
        return Ok(false);
    }
    cx.vm.charge_fuel(((end - start) / 64 + 1) as u64)?;
    if let ObjectKind::Array { elements, .. } = &mut cx.vm.heap.obj_mut(o).kind {
        elements[start..end].fill(val);
    }
    Ok(true)
}

/// Dense fast path for `Array.prototype.join` when all elements are primitive
/// (nullish, numbers, well-formed strings, booleans) and there are no holes.
pub(super) fn fast_join(
    cx: &mut JsContext<'_>,
    o: ObjId,
    len: usize,
    sep: Option<StrId>,
) -> JsResult<Option<JsValue>> {
    if sep.is_some_and(|s| cx.vm.heap.is_ill_formed(s)) || cx.vm.has_proxy_in_chain(o) {
        return Ok(None);
    }
    let dense = matches!(
        &cx.vm.heap.obj(o).kind,
        ObjectKind::Array { elements, len: al, .. } if *al as usize == len && elements.len() == len
    );
    if !dense {
        return Ok(None);
    }
    if len == 0 {
        return Ok(Some(JsValue::from_str_id(cx.vm.empty_str)));
    }
    let sep_rc: Option<Rc<str>> = sep.map(|s| cx.vm.heap.str(s).clone());
    let sep_str: &str = sep_rc.as_deref().unwrap_or(",");
    let sep_big = sep_str.len() > 16;
    let mut out = String::with_capacity((len.saturating_mul(2 + sep_str.len())).min(1 << 20));
    let mut int_buf = [0u8; 16];
    for i in 0..len {
        if (i & 63) == 0 {
            cx.vm.charge_fuel(1)?;
            cx.vm.check_string_len(out.len())?;
        }
        let Some(v) = dense_elem_if_present(cx.vm, o, i) else {
            return Ok(None);
        };
        if i > 0 {
            if sep_big {
                cx.vm.check_string_len(out.len().saturating_add(sep_str.len()))?;
            }
            out.push_str(sep_str);
        }
        if v.is_nullish() {
            continue;
        } else if let Some(n) = v.as_int() {
            out.push_str(format_i32_buf(n, &mut int_buf));
        } else if let Some(f) = v.as_number() {
            write_number_to_buf(f, &mut out);
        } else if let Some(sid) = v.as_str_id() {
            if cx.vm.heap.is_ill_formed(sid) {
                return Ok(None);
            }
            let slen = cx.vm.heap.str_entry(sid).byte_len();
            if slen > 64 {
                cx.vm.check_string_len(out.len().saturating_add(slen))?;
            }
            out.push_str(cx.vm.heap.str(sid));
        } else if let Some(b) = v.as_bool() {
            out.push_str(if b { "true" } else { "false" });
        } else {
            return Ok(None);
        }
    }
    cx.vm.check_string_len(out.len())?;
    Ok(Some(cx.vm.new_string(&out)))
}

/// Bulk-extends a plain non-species `concat` output array from a dense packed source array.
pub(super) fn fast_concat_item(cx: &mut JsContext<'_>, out_obj: ObjId, src: ObjId, len: usize) -> JsResult<bool> {
    if !is_dense_packed(cx.vm, src, len) {
        return Ok(false);
    }
    cx.vm.check_alloc(len.saturating_mul(8))?;
    cx.vm.charge_fuel((len / 64 + 1) as u64)?;
    let copied = cx.vm.dense_elements(src).unwrap().clone();
    if let ObjectKind::Array { elements, len: out_len, .. } = &mut cx.vm.heap.obj_mut(out_obj).kind {
        elements.extend_from_slice(&copied);
        *out_len = elements.len() as u32;
    }
    cx.vm.heap.note_alloc(len.saturating_mul(8));
    Ok(true)
}

/// Dense collect for `Array.prototype.sort`: skips `has_index` + `get_index` per element.
pub(super) fn fast_sort_collect(cx: &mut JsContext<'_>, o: ObjId, len: usize) -> JsResult<Option<(Vec<JsValue>, usize)>> {
    if !is_dense_packed(cx.vm, o, len) {
        return Ok(None);
    }
    cx.vm.charge_fuel((len / 64 + 1) as u64)?;
    let mut items = Vec::with_capacity(len);
    let mut undefined_count = 0usize;
    if let ObjectKind::Array { elements, .. } = &cx.vm.heap.obj(o).kind {
        for &v in elements {
            if v.is_undefined() {
                undefined_count += 1;
            } else {
                items.push(v);
            }
        }
    }
    cx.vm.temp_roots.extend_from_slice(&items);
    Ok(Some((items, undefined_count)))
}

/// Zero-alloc default lexicographic sort fast paths for all-`i32` or all-ASCII-string slices.
pub(super) fn fast_sort_default(cx: &mut JsContext<'_>, items: &mut [JsValue]) -> JsResult<bool> {
    if items.len() <= 1 {
        return Ok(true);
    }
    if items.iter().all(|v| v.is_int()) {
        cx.vm.charge_fuel((items.len().saturating_mul(16) / 64 + 1) as u64)?;
        items.sort_by(|a, b| {
            let (mut ba, mut bb) = ([0u8; 16], [0u8; 16]);
            format_i32_buf(a.as_int().unwrap(), &mut ba).cmp(format_i32_buf(b.as_int().unwrap(), &mut bb))
        });
        return Ok(true);
    }
    if items
        .iter()
        .all(|v| v.as_str_id().is_some_and(|s| !cx.vm.heap.is_ill_formed(s) && cx.vm.heap.str_entry(s).is_ascii()))
    {
        cx.vm.charge_fuel((items.len().saturating_mul(16) / 64 + 1) as u64)?;
        let heap = &cx.vm.heap;
        items.sort_by(|a, b| heap.str(a.as_str_id().unwrap()).cmp(heap.str(b.as_str_id().unwrap())));
        return Ok(true);
    }
    Ok(false)
}

/// Dense writeback for `Array.prototype.sort` when the array remained dense and packed.
pub(super) fn fast_sort_writeback(
    cx: &mut JsContext<'_>,
    o: ObjId,
    len: usize,
    items: &[JsValue],
    undefined_count: usize,
) -> bool {
    if items.len() + undefined_count != len || cx.vm.has_proxy_in_chain(o) {
        return false;
    }
    let obj_ref = cx.vm.heap.obj(o);
    if obj_ref.is_proto() || cx.vm.heap.shapes.is_dictionary(obj_ref.shape()) {
        return false;
    }
    if let ObjectKind::Array { elements, len: al, .. } = &mut cx.vm.heap.obj_mut(o).kind {
        if *al as usize == len && elements.len() == len && !elements.iter().any(|v| v.is_hole()) {
            elements[..items.len()].copy_from_slice(items);
            elements[items.len()..len].fill(JsValue::UNDEFINED);
            return true;
        }
    }
    false
}

/// Dense fast path for `Array.prototype.toReversed`.
pub(super) fn fast_to_reversed(cx: &mut JsContext<'_>, o: ObjId, len: usize) -> JsResult<Option<JsValue>> {
    if !is_dense_packed(cx.vm, o, len) {
        return Ok(None);
    }
    cx.vm.charge_fuel((len / 64 + 1) as u64)?;
    let mut rev = cx.vm.dense_elements(o).unwrap().clone();
    rev.reverse();
    Ok(Some(JsValue::from_obj(cx.vm.new_array(rev))))
}

/// Dense fast path for `Array.prototype.with`.
pub(super) fn fast_with_value(
    cx: &mut JsContext<'_>,
    o: ObjId,
    len: usize,
    idx: usize,
    val: JsValue,
) -> JsResult<Option<JsValue>> {
    if !is_dense_packed(cx.vm, o, len) {
        return Ok(None);
    }
    cx.vm.charge_fuel((len / 64 + 1) as u64)?;
    let mut copy = cx.vm.dense_elements(o).unwrap().clone();
    copy[idx] = val;
    Ok(Some(JsValue::from_obj(cx.vm.new_array(copy))))
}
