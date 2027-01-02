//! Spec-exact dense fast paths for `Array.prototype` methods (`Slice 5`).
//!
//! Every fast path verifies the exact ECMA-262 preconditions (no Proxy/deferred-ns
//! in prototype chain, non-dictionary dense backing store matching `len`, no holes
//! where prototype lookup or accessors could be observable) and falls back cleanly
//! to the generic property-protocol implementation on any deopt.

use crate::error::JsResult;
use crate::js_string::format_i32_buf;
use crate::value::{write_number_to_buf, JsValue, ObjId, StrId};
use crate::vm::{JsContext, Vm};

/// O(1) dense read for `arr[i]` that proves BOTH `HasProperty(arr, i)` AND gets its value.
/// Returns `None` if `arr` is not an Array, is dictionary/sparse, `i >= elements.len()`, or slot is HOLE.
#[inline]
pub(crate) fn dense_elem_if_present(vm: &Vm, o: ObjId, i: usize) -> Option<JsValue> {
    let value = *vm.array_elements(o)?.get(i)?;
    (!value.is_hole()).then_some(value)
}

/// Whether any element is a hole. Folds whole blocks, so the compiler
/// compares several elements at once.
pub(super) fn has_holes(elements: &[JsValue]) -> bool {
    elements.chunks(32).any(|block| block.iter().fold(false, |hole, v| hole | v.is_hole()))
}

/// The first element, from the front or from the `back`, that is a hole or
/// equals `target`: `===`, or SameValueZero with `same_value_zero`. Only
/// strings and BigInts need their contents read, and only numbers their value.
fn first_hit(vm: &Vm, elements: &[JsValue], target: JsValue, back: bool, same_value_zero: bool) -> Option<usize> {
    #[inline]
    fn find(elements: &[JsValue], back: bool, mut hit: impl FnMut(JsValue) -> bool) -> Option<usize> {
        if back { elements.iter().rposition(|&v| hit(v)) } else { elements.iter().position(|&v| hit(v)) }
    }
    // In a run of tagged integers, only a change of tag or an
    // equal payload can end the search. Check a block at a time,
    // resuming the numeric comparison at the first uncertain block.
    if let Some(i) = target.as_int().filter(|_| !back) {
        let mut start = 0;
        for block in elements.chunks_exact(16) {
            let changed = block.iter().fold(0, |flags, v| {
                let diff = v.bits() ^ target.bits();
                flags | (diff >> 32) as u32 | u32::from(diff as u32 == 0)
            });
            if changed != 0 { break; }
            start += block.len();
        }
        let hit = |v: &JsValue| v.as_number() == Some(f64::from(i)) || v.is_hole();
        return elements[start..].iter().position(hit).map(|p| start + p);
    }
    match target.as_number() {
        Some(n) if n.is_nan() && same_value_zero => {
            find(elements, back, |v| v.is_hole() || v.as_number().is_some_and(f64::is_nan))
        }
        Some(n) => find(elements, back, |v| v.as_number() == Some(n) || v.is_hole()),
        None if target.is_string() || target.is_bigint() => {
            find(elements, back, |v| v.is_hole() || vm.strict_equals(v, target))
        }
        None => find(elements, back, |v| v == target || v.is_hole()),
    }
}

/// True when `o` is a plain dense Array of exact length `expected_len` with no
/// holes and no Proxy / deferred module namespace on its prototype chain.
#[inline]
pub(super) fn is_dense_packed(vm: &Vm, o: ObjId, expected_len: usize) -> bool {
    if vm.has_proxy_in_chain(o) {
        return false;
    }
    vm.dense_elements(o).is_some_and(|elements| elements.len() == expected_len && !has_holes(elements))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Search {
    IndexOf,
    LastIndexOf,
    Includes,
}

const SCAN_CHUNK: usize = 4096;

/// One complete forward search with the same charge as fast_search.
/// A hole can consult the prototype, so leave the whole call untouched.
pub(super) fn plain_includes(vm: &Vm, this: JsValue, args: &[JsValue]) -> Option<(JsValue, u8)> {
    let &[target] = args else { return None };
    let id = this.as_obj()?;
    let elements = vm.dense_elements(id)?;
    if elements.is_empty() { return Some((JsValue::FALSE, 0)); }
    if elements.len() > SCAN_CHUNK || vm.has_proxy_in_chain(id) { return None; }
    let (found, scanned) = match first_hit(vm, elements, target, false, true) {
        Some(i) if elements[i].is_hole() => return None,
        Some(i) => (JsValue::TRUE, i),
        None => (JsValue::FALSE, elements.len()),
    };
    Some((found, u8::try_from(scanned / 64 + 1).ok()?))
}

/// Search dense chunks, leaving the unexamined range to the property protocol.
/// At a hole we must resume *at* that index: the prototype may supply a value.
pub(super) fn fast_search(
    cx: &mut JsContext<'_>,
    o: ObjId,
    len: usize,
    target: JsValue,
    method: Search,
    remaining: &mut std::ops::Range<usize>,
) -> JsResult<Option<usize>> {
    let back = method == Search::LastIndexOf;
    if !cx.vm.dense_elements(o).is_some_and(|elements| elements.len() == len) {
        // An ordinary array-like can have a run of own indexed data properties
        // in slot order. Leave the first gap, accessor or reordered slot for
        // the general HasProperty / Get loop. The length was read by the caller.
        let obj = cx.vm.heap.obj(o);
        if obj.is_exotic() { return Ok(None); }
        let props = &cx.vm.heap.shapes.get(obj.shape()).props;
        let mut scanned = 0;
        let mut hit = None;
        while remaining.start < remaining.end {
            let i = if back { remaining.end - 1 } else { remaining.start };
            let Some(p) = props.get(i) else { break };
            if p.atom.as_index() != Some(i as u32) || p.flags.accessor() { break; }
            let v = obj.get_slot_raw(i);
            if v.is_hole() { break; }
            if back { remaining.end -= 1; } else { remaining.start += 1; }
            scanned += 1;
            let equal = if method == Search::Includes { cx.vm.same_value_zero(v, target) } else { cx.vm.strict_equals(v, target) };
            if equal {
                hit = Some(i);
                break;
            }
            if scanned == SCAN_CHUNK { break; }
        }
        if scanned != 0 { cx.vm.charge_fuel((scanned / 64 + 1) as u64)?; }
        return Ok(hit);
    }
    if cx.vm.has_proxy_in_chain(o) { return Ok(None); }
    while remaining.start < remaining.end {
        let (lo, hi) = if back {
            (remaining.end.saturating_sub(SCAN_CHUNK).max(remaining.start), remaining.end)
        } else {
            (remaining.start, (remaining.start + SCAN_CHUNK).min(remaining.end))
        };
        let part = &cx.vm.array_elements(o).unwrap()[lo..hi];
        if let Some(offset) = first_hit(cx.vm, part, target, back, method == Search::Includes) {
            let index = lo + offset;
            let hole = part[offset].is_hole();
            // The reverse search charges through the hit; the forward search charges up to it.
            let scanned = if back { hi - index } else { offset };
            cx.vm.charge_fuel((scanned / 64 + 1) as u64)?;
            if !hole {
                return Ok(Some(index));
            }
            if back {
                remaining.end = index + 1;
            } else {
                remaining.start = index;
            }
            return Ok(None);
        }
        cx.vm.charge_fuel(((hi - lo) / 64 + 1) as u64)?;
        if back {
            remaining.end = lo;
        } else {
            remaining.start = hi;
        }
    }
    Ok(None)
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
    let has_hole = match cx.vm.dense_elements(o) {
        Some(elements) if elements.len() == len && end <= len => has_holes(&elements[start..end]),
        _ => return Ok(false),
    };
    if has_hole && (!extensible || cx.vm.proto_guards_index(o, start, end)) {
        return Ok(false);
    }
    cx.vm.charge_fuel(((end - start) / 64 + 1) as u64)?;
    if let Some(array) = cx.vm.array_data_mut(o) {
        array.elements[start..end].fill(val);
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
    let dense = cx.vm.dense_elements(o).is_some_and(|elements| elements.len() == len);
    if !dense {
        return Ok(None);
    }
    if len == 0 {
        return Ok(Some(JsValue::from_str_id(cx.vm.empty_str)));
    }
    let separator = sep.map(|s| cx.vm.heap.str_buf(s));
    let sep_str = separator.as_deref().unwrap_or(",");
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
    cx.reserve_alloc(len.saturating_mul(8), "Invalid array length")?;
    cx.vm.charge_fuel((len / 64 + 1) as u64)?;
    let copied = cx.vm.dense_elements(src).unwrap().clone();
    if let Some(array) = cx.vm.array_data_mut(out_obj) {
        array.elements.extend_from_slice(&copied);
        array.len = u32::try_from(array.elements.len()).expect("an array's length fits u32");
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
    if let Some(array) = cx.vm.array_data(o) {
        for &v in &array.elements {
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
    if let Some(array) = cx.vm.array_data_mut(o) {
        let elements = &mut array.elements;
        if array.len as usize == len && elements.len() == len && !has_holes(elements) {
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
