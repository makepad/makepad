//! `Array` and `Array.prototype` (ECMA-262 §23.1).
//!
//! The methods are generic over array-likes, as the specification has them:
//! they read `length` and elements through ordinary property access. Arrays
//! with a dense backing store take a direct path where it pays.

use super::array_fast::{
    fast_concat_item, fast_fill, fast_join, fast_search, fast_sort_collect,
    fast_sort_default, fast_sort_writeback, has_holes, Search,
};
pub(super) use super::array_iter::merge_sort;
use super::array_iter::{
    at, copy_within, each, flat, flat_map, reduce, to_reversed, to_sorted, to_spliced, with_value, Each,
};
use super::{arg, constructor, methods, relative_index};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags, SlotValue};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::ops::Range;

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.array_proto;
    let ctor = constructor(vm, "Array", 1, array_ctor, proto);
    methods(vm, ctor, &[("isArray", 1, is_array), ("of", 0, of), ("from", 1, from)]);
    super::species(vm, ctor);
    vm.realm.array_ctor = ctor;
    if let Some((SlotValue::Accessor { get: Some(get), .. }, _)) = vm.get_own(ctor, Atom::SYM_SPECIES) {
        vm.realm.array_species = get;
    }
    let unscopables = vm.alloc_object(None, ObjectKind::Ordinary);
    for name in [
        "at", "copyWithin", "entries", "fill", "find", "findIndex", "findLast", "findLastIndex", "flat", "flatMap",
        "includes", "keys", "toReversed", "toSorted", "toSpliced", "values",
    ] {
        let key = vm.atoms.intern(name);
        vm.define_value(unscopables, key, JsValue::TRUE, PropFlags::DEFAULT);
    }
    vm.define_value(proto, Atom::SYM_UNSCOPABLES, JsValue::from_obj(unscopables), PropFlags(PropFlags::CONFIGURABLE));
    methods(
        vm,
        proto,
        &[
            ("at", 1, at),
            ("flat", 0, flat),
            ("flatMap", 1, flat_map),
            ("copyWithin", 2, copy_within),
            ("findLast", 1, |cx, t, a| each(cx, t, a, Each::FindLast, false)),
            ("findLastIndex", 1, |cx, t, a| each(cx, t, a, Each::FindLastIndex, false)),
            ("toReversed", 0, to_reversed),
            ("toSorted", 1, to_sorted),
            ("toSpliced", 2, to_spliced),
            ("with", 2, with_value),
            ("push", 1, push),
            ("pop", 0, pop),
            ("shift", 0, shift),
            ("unshift", 1, unshift),
            ("slice", 2, slice),
            ("splice", 2, splice),
            ("concat", 1, concat),
            ("join", 1, join),
            ("reverse", 0, reverse),
            ("indexOf", 1, |cx, t, a| search(cx, t, a, Search::IndexOf)),
            ("lastIndexOf", 1, |cx, t, a| search(cx, t, a, Search::LastIndexOf)),
            ("includes", 1, includes),
            ("forEach", 1, |cx, t, a| each(cx, t, a, Each::ForEach, false)),
            ("map", 1, |cx, t, a| each(cx, t, a, Each::Map, false)),
            ("filter", 1, |cx, t, a| each(cx, t, a, Each::Filter, false)),
            ("reduce", 1, reduce::<false>),
            ("reduceRight", 1, reduce::<true>),
            ("some", 1, |cx, t, a| each(cx, t, a, Each::Some, false)),
            ("every", 1, |cx, t, a| each(cx, t, a, Each::Every, false)),
            ("find", 1, |cx, t, a| each(cx, t, a, Each::Find, false)),
            ("findIndex", 1, |cx, t, a| each(cx, t, a, Each::FindIndex, false)),
            ("fill", 1, fill),
            ("sort", 1, sort),
            ("toString", 0, to_string),
            ("toLocaleString", 0, to_locale_string),
        ],
    );
}

impl Vm {
    /// A host can replace a native callback without replacing its JS function.
    #[inline]
    pub(crate) fn is_array_constructor(&self, ctor: ObjId) -> bool {
        if ctor != self.realm.array_ctor || self.fn_realm(ctor) != self.current_realm { return false; }
        let ObjectKind::NativeFn { func, is_ctor: true, .. } = self.heap.obj(ctor).kind else { return false };
        std::ptr::fn_addr_eq(self.natives[func.0 as usize], array_ctor as crate::vm::NativeCallback)
    }
}

fn array_ctor(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let default = cx.vm.realm.array_proto;
    let nt = cx.vm.native_new_target;
    let proto = cx.prototype_for_new(nt, default)?;
    let arr = match args {
        [n] if n.is_number() => {
            let len = n.as_number().unwrap_or(0.0);
            if len < 0.0 || len.fract() != 0.0 || len > 4294967295.0 {
                return Err(cx.vm.range_error("Invalid array length"));
            }
            let len = cx.to_uint32(*n)?;
            cx.vm.new_array_with_len(len)
        }
        _ => cx.vm.new_array(args.to_vec()),
    };
    cx.vm.set_object_proto(arr, Some(proto));
    Ok(JsValue::from_obj(arr))
}

pub(super) fn is_array(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(cx.mop_is_array(arg(args, 0))?))
}

/// The array `Array.from` and `Array.of` fill: a plain one, unless `this` is
/// another constructor, which is then called with `len` (or no argument).
fn out_of_this(cx: &mut JsContext<'_>, this: JsValue, len: Option<usize>) -> JsResult<Out> {
    if this.as_obj() == Some(cx.vm.realm.array_ctor) || !cx.is_constructor(this) {
        if len.is_some_and(|n| n > MAX_ARRAY_LENGTH) {
            return Err(cx.vm.range_error("Invalid array length"));
        }
        return Ok(Out::new(cx, None));
    }
    let len = len.map(|n| JsValue::number(n as f64));
    match cx.construct(this, len.as_slice(), this)?.as_obj() {
        Some(o) => Ok(Out::new(cx, Some(o))),
        None => Err(cx.vm.type_error("The constructor did not return an object")),
    }
}

fn of(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut out = out_of_this(cx, this, Some(args.len()))?;
    for v in args {
        out.push(cx, *v)?;
    }
    out.finish(cx)
}

/// The iterable path interleaves each map call with the next iterator step.
fn from(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let source = arg(args, 0);
    if source.is_nullish() {
        return Err(cx.vm.type_error("Array.from requires an array-like object"));
    }
    let map_fn = arg(args, 1);
    if !map_fn.is_undefined() && !cx.vm.is_callable(map_fn) {
        return Err(cx.vm.type_error("Array.from: the mapping argument is not a function"));
    }
    let method = cx.get_v(source, Atom::SYM_ITERATOR)?;
    let length = if method.is_nullish() { Some(cx.length_of(source)?) } else { None };
    let mut out = out_of_this(cx, this, length)?;
    let mut add = |cx: &mut JsContext<'_>, v: JsValue, i: usize| {
        let v = if map_fn.is_undefined() { v } else { cx.call(map_fn, arg(args, 2), &[v, JsValue::number(i as f64)])? };
        out.push(cx, v)
    };
    match length {
        Some(length) => {
            for i in 0..length {
                cx.vm.tick()?;
                let v = cx.get_index(source, i)?;
                add(cx, v, i)?;
            }
        }
        None => super::iterator::consume(cx, source, method, &mut add)?,
    }
    out.finish(cx)
}

/// `ToObject(this)`, kept alive for the rest of the native call.
pub(super) fn this_object(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<(ObjId, JsValue)> {
    let o = cx.to_object(this)?;
    Ok((o, cx.root(JsValue::from_obj(o))))
}

pub(super) fn callback(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<JsValue> {
    if cx.vm.is_callable(v) {
        Ok(v)
    } else {
        Err(cx.vm.type_error("The callback argument is not a function"))
    }
}

/// A new empty array, kept alive for the rest of the native call.
pub(super) fn new_rooted_array(cx: &mut JsContext<'_>) -> ObjId {
    let arr = cx.vm.new_array(Vec::new());
    cx.root(JsValue::from_obj(arr));
    arr
}

/// Appends to an array this module created (dense, ordinary).
pub(super) fn append(vm: &mut Vm, arr: ObjId, v: JsValue) {
    if let Some(array) = vm.heap.array_mut_for_value(arr, v) {
        array.elements.push(v);
        array.len = u32::try_from(array.elements.len()).expect("an array's length fits u32");
    }
    vm.heap.note_alloc(8);
}

/// The longest array, and the largest `length` of an array-like.
pub(super) const MAX_ARRAY_LENGTH: usize = u32::MAX as usize;
const MAX_LENGTH: u64 = 9_007_199_254_740_991;

/// The TypeError of a method that would make `this` longer than 2^53 - 1.
pub(super) fn check_grown_length(cx: &mut JsContext<'_>, len: usize) -> JsResult<()> {
    if (len as u64) > MAX_LENGTH {
        return Err(cx.vm.type_error("The array-like would be longer than 2^53 - 1"));
    }
    Ok(())
}

/// `ArraySpeciesCreate(original, len)`. `None` stands for a plain new array:
/// `original` is no array, or its `constructor` is `%Array%` with the
/// built-in `@@species` getter (two property reads on that common path), or
/// the species is `undefined` or `null`.
pub(super) fn species_create(cx: &mut JsContext<'_>, original: ObjId, len: usize) -> JsResult<Option<ObjId>> {
    // `ArrayCreate(len)`: no array is longer than 2^32 - 1.
    let plain = |cx: &mut JsContext<'_>| if len > MAX_ARRAY_LENGTH { Err(cx.vm.range_error("Invalid array length")) } else { Ok(None) };
    let this = JsValue::from_obj(original);
    if !cx.mop_is_array(this)? {
        return plain(cx);
    }
    let mut ctor = cx.get_prop(original, Atom::CONSTRUCTOR, this)?;
    if let Some(c) = ctor.as_obj() {
        if cx.is_constructor(ctor) {
            let realm_c = cx.get_function_realm(c)?;
            if realm_c != cx.vm.current_realm && c == cx.vm.realm_ref(realm_c).array_ctor {
                return plain(cx);
            }
        }
        if c == cx.vm.realm.array_ctor
            && matches!(cx.vm.get_own(c, Atom::SYM_SPECIES), Some((SlotValue::Accessor { get: Some(g), .. }, _)) if g == cx.vm.realm.array_species)
        {
            return plain(cx);
        }
        ctor = cx.get_prop(c, Atom::SYM_SPECIES, ctor)?;
        if ctor.is_null() {
            return plain(cx);
        }
    }
    // A `constructor` that is no object, `null` included, constructs nothing.
    if ctor.is_undefined() {
        return plain(cx);
    }
    if !cx.is_constructor(ctor) {
        return Err(cx.vm.type_error("object.constructor[Symbol.species] is not a constructor"));
    }
    let made = cx.construct(ctor, &[JsValue::number(len as f64)], ctor)?;
    match made.as_obj() {
        Some(o) => Ok(Some(o)),
        None => Err(cx.vm.type_error("The species constructor did not return an object")),
    }
}

/// The array a method builds: a plain dense array of this module's own, or
/// the object `species_create` made, which is written through
/// `CreateDataPropertyOrThrow`.
pub(super) struct Out {
    pub(super) obj: ObjId,
    pub(super) species: bool,
    next: usize,
}

impl Out {
    /// Kept alive for the rest of the native call.
    pub(super) fn new(cx: &mut JsContext<'_>, target: Option<ObjId>) -> Out {
        Self::new_with_cap(cx, target, 0)
    }

    pub(super) fn new_with_cap(cx: &mut JsContext<'_>, target: Option<ObjId>, cap: usize) -> Out {
        match target {
            Some(obj) => {
                cx.root(JsValue::from_obj(obj));
                Out { obj, species: true, next: 0 }
            }
            None => {
                let arr = cx.vm.new_array(Vec::with_capacity(cap.min(1 << 20)));
                cx.root(JsValue::from_obj(arr));
                Out { obj: arr, species: false, next: 0 }
            }
        }
    }

    pub(super) fn create(cx: &mut JsContext<'_>, original: ObjId, len: usize) -> JsResult<Out> {
        let target = species_create(cx, original, len)?;
        let cap = if target.is_none() {
            cx.vm.dense_elements(original).map_or(0, Vec::len).min(len)
        } else {
            0
        };
        Ok(Out::new_with_cap(cx, target, cap))
    }

    /// The next element is `v`; a hole leaves it absent.
    pub(super) fn push(&mut self, cx: &mut JsContext<'_>, v: JsValue) -> JsResult<()> {
        if !self.species {
            append(cx.vm, self.obj, v);
        } else if !v.is_hole() {
            let defined = cx.with_temp_roots(|cx| {
                cx.root(v);
                let key = cx.index_key(self.next);
                cx.mop_define_own_prop(self.obj, key, super::object::PropDesc::data(v))
            })?;
            if !defined {
                return Err(cx.vm.type_error(&format!("Cannot define element {} of the result", self.next)));
            }
        }
        self.next += 1;
        Ok(())
    }

    /// Copy the present properties in order, preserving holes in the result.
    fn copy_from(&mut self, cx: &mut JsContext<'_>, source: ObjId, range: Range<usize>) -> JsResult<()> {
        for i in range {
            cx.vm.tick()?;
            let v = get_present(cx, source, i)?.unwrap_or(JsValue::HOLE);
            self.push(cx, v)?;
        }
        Ok(())
    }

    /// The methods that end with `Set(A, "length", n, true)` call this.
    fn finish(self, cx: &mut JsContext<'_>) -> JsResult<JsValue> {
        if self.species {
            set_length(cx, self.value(), self.next)?;
        }
        Ok(self.value())
    }

    pub(super) fn value(&self) -> JsValue {
        JsValue::from_obj(self.obj)
    }
}

fn set_length(cx: &mut JsContext<'_>, obj: JsValue, len: usize) -> JsResult<()> {
    cx.set_or_throw(obj, Atom::LENGTH, JsValue::number(len as f64))
}

fn set_index(cx: &mut JsContext<'_>, obj: JsValue, index: usize, v: JsValue) -> JsResult<()> {
    let key = cx.index_key(index);
    cx.set_or_throw(obj, key, v)
}

pub(super) fn has_index(cx: &mut JsContext<'_>, obj: ObjId, index: usize) -> JsResult<bool> {
    let key = match cx.lookup_index_key(index) {
        Some(k) => k, None if cx.vm.has_proxy_in_chain(obj) => cx.index_key(index), None => return Ok(false),
    };
    cx.mop_has(obj, key)
}

pub(super) fn get_present(cx: &mut JsContext<'_>, obj: ObjId, index: usize) -> JsResult<Option<JsValue>> {
    if has_index(cx, obj, index)? {
        cx.get_index(JsValue::from_obj(obj), index).map(Some)
    } else {
        Ok(None)
    }
}

fn delete_index(cx: &mut JsContext<'_>, obj: ObjId, index: usize) -> JsResult<()> {
    let key = match cx.lookup_index_key(index) {
        Some(k) => k, None if cx.vm.is_proxy(obj) => cx.index_key(index), None => return Ok(()),
    };
    if cx.mop_delete(obj, key)? { Ok(()) } else { Err(cx.vm.type_error("Cannot delete array element")) }
}

/// A missing source property deletes its destination. The caller chooses
/// the traversal order since every step may invoke proxy traps.
pub(super) fn copy_index(cx: &mut JsContext<'_>, o: ObjId, from: usize, to: usize) -> JsResult<()> {
    cx.vm.tick()?;
    if let Some(value) = get_present(cx, o, from)? {
        set_index(cx, JsValue::from_obj(o), to, value)
    } else {
        delete_index(cx, o, to)
    }
}

pub(super) fn push_dense(vm: &mut Vm, this: JsValue, args: &[JsValue]) -> Option<JsValue> {
    let o = this.as_obj()?;
    if !vm.can_extend_dense(o) { return None; }
    Some(JsValue::number(vm.extend_dense_elements(o, args)?.into()))
}

pub(super) fn push(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if let Some(length) = push_dense(cx.vm, this, args) { return Ok(length); }
    let (o, obj) = this_object(cx, this)?;
    // A nonstandard chain can still allow this particular range of writes.
    if cx.vm.dense_append_target(o) && !cx.vm.has_proxy_in_chain(o) {
        if let Some(old) = cx.vm.dense_elements(o).map(Vec::len) {
            if !cx.vm.proto_guards_index(o, old, old.saturating_add(args.len())) {
                if let Some(len) = cx.vm.extend_dense_elements(o, args) { return Ok(JsValue::number(len.into())); }
            }
        }
    }
    let mut len = cx.length_of(obj)?;
    check_grown_length(cx, len.saturating_add(args.len()))?;
    for &v in args {
        set_index(cx, obj, len, v)?;
        len += 1;
    }
    set_length(cx, obj, len)?;
    Ok(JsValue::number(len as f64))
}

pub(super) fn pop_dense(vm: &mut Vm, this: JsValue, _args: &[JsValue]) -> Option<JsValue> {
    let o = this.as_obj()?;
    let a = vm.heap.array_mut_for_value(o, JsValue::UNDEFINED)?;
    if !a.length_writable || a.elements.len() != a.len as usize || a.elements.last().is_some_and(|v| v.is_hole()) {
        return None;
    }
    let last = a.elements.pop().unwrap_or(JsValue::UNDEFINED);
    a.len = a.elements.len() as u32;
    Some(last)
}

pub(super) fn pop(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if let Some(last) = pop_dense(cx.vm, this, args) {
        return Ok(last);
    }
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    if len == 0 {
        set_length(cx, obj, 0)?;
        return Ok(JsValue::UNDEFINED);
    }
    let v = cx.get_index(obj, len - 1)?;
    cx.root(v);
    delete_index(cx, o, len - 1)?;
    set_length(cx, obj, len - 1)?;
    Ok(v)
}

fn shift(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    if let Some(elements) = cx.vm.dense_elements_mut(o) {
        if elements.is_empty() {
            return Ok(JsValue::UNDEFINED);
        }
        if !has_holes(elements) {
            let v = elements.remove(0);
            cx.vm.sync_array_len(o);
            return Ok(v);
        }
    }
    let len = cx.length_of(obj)?;
    if len == 0 {
        set_length(cx, obj, 0)?;
        return Ok(JsValue::UNDEFINED);
    }
    let first = cx.get_index(obj, 0)?;
    cx.root(first);
    for i in 1..len {
        copy_index(cx, o, i, i - 1)?;
    }
    delete_index(cx, o, len - 1)?;
    set_length(cx, obj, len - 1)?;
    Ok(first)
}

fn unshift(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    if cx.vm.heap.obj(o).extensible() && !cx.vm.has_proxy_in_chain(o) {
        let guarded = cx.vm.index_guards && {
            let old = cx.vm.dense_elements(o).map_or(0, Vec::len);
            cx.vm.proto_guards_index(o, 0, old + args.len())
        };
        if let Some(elements) = cx.vm.dense_elements_mut(o).filter(|_| !guarded) {
            elements.splice(0..0, args.iter().copied());
            let len = elements.len();
            cx.vm.heap.note_alloc(args.len() * 8);
            cx.vm.sync_array_len(o);
            return Ok(JsValue::number(len as f64));
        }
    }
    let len = cx.length_of(obj)?;
    let n = args.len();
    if n > 0 {
        check_grown_length(cx, len.saturating_add(n))?;
        for i in (0..len).rev() {
            copy_index(cx, o, i, i + n)?;
        }
        for (i, &v) in args.iter().enumerate() {
            set_index(cx, obj, i, v)?;
        }
    }
    set_length(cx, obj, len + n)?;
    Ok(JsValue::number((len + n) as f64))
}

fn slice(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    let range = super::slice_range(cx, args, len)?;
    let target = species_create(cx, o, range.len())?;
    if target.is_none() {
        if let Some(elements) = cx.vm.dense_elements(o).filter(|_| !cx.vm.has_proxy_in_chain(o)) {
            let part = elements.get(range.start..range.end.min(elements.len())).unwrap_or(&[]).to_vec();
            return Ok(JsValue::from_obj(cx.vm.new_array(part)));
        }
    }
    let mut out = Out::new(cx, target);
    out.copy_from(cx, o, range)?;
    out.finish(cx)
}

pub(super) fn splice_range(cx: &mut JsContext<'_>, args: &[JsValue], len: usize) -> JsResult<Range<usize>> {
    let start = relative_index(cx, arg(args, 0), len, 0)?;
    let delete_count = match args.len() {
        0 => 0,
        1 => len - start,
        _ => (cx.to_integer(args[1])?.max(0.0) as usize).min(len - start),
    };
    Ok(start..start + delete_count)
}

fn splice(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    let range = splice_range(cx, args, len)?;
    let start = range.start;
    let delete_count = range.len();
    let items = args.get(2..).unwrap_or(&[]);
    check_grown_length(cx, (len - delete_count).saturating_add(items.len()))?;
    let target = species_create(cx, o, delete_count)?;
    if target.is_none() && cx.vm.heap.obj(o).extensible() && !cx.vm.has_proxy_in_chain(o) {
        let guarded = cx.vm.index_guards && {
            let old = cx.vm.dense_elements(o).map_or(0, Vec::len);
            cx.vm.proto_guards_index(o, start, old.max(start + items.len()))
        };
        if let Some(elements) = cx.vm.dense_elements_mut(o).filter(|e| !guarded && !has_holes(e)) {
            if range.end <= elements.len() {
                let removed: Vec<JsValue> = elements.splice(range, items.iter().copied()).collect();
                cx.vm.sync_array_len(o);
                cx.vm.heap.note_alloc(items.len().saturating_sub(delete_count) * 8);
                return Ok(JsValue::from_obj(cx.vm.new_array(removed)));
            }
        }
    }
    let mut removed = Out::new(cx, target);
    removed.copy_from(cx, o, range)?;
    let removed = removed.finish(cx)?;
    let n = items.len();
    let tail = len - start - delete_count;
    // Move the tail to its new place, from the end that does not overwrite
    // what is still to be moved.
    let move_one = |cx: &mut JsContext<'_>, k: usize| copy_index(cx, o, start + delete_count + k, start + n + k);
    if n < delete_count {
        for k in 0..tail {
            move_one(cx, k)?;
        }
        for i in (len - delete_count + n..len).rev() {
            cx.vm.tick()?;
            delete_index(cx, o, i)?;
        }
    } else if n > delete_count {
        for k in (0..tail).rev() {
            move_one(cx, k)?;
        }
    }
    for (i, &v) in items.iter().enumerate() {
        set_index(cx, obj, start + i, v)?;
    }
    set_length(cx, obj, len - delete_count + n)?;
    Ok(removed)
}

fn concat(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (this_obj, obj) = this_object(cx, this)?;
    let mut out = Out::create(cx, this_obj, 0)?;
    for item in std::iter::once(obj).chain(args.iter().copied()) {
        let spreadable = match item.as_obj() {
            Some(o) => {
                let flag = cx.get_prop(o, Atom::SYM_IS_CONCAT_SPREADABLE, item)?;
                if flag.is_undefined() {
                    cx.mop_is_array(item)?
                } else {
                    cx.vm.truthy(flag)
                }
            }
            None => false,
        };
        if !spreadable {
            out.push(cx, item)?;
            continue;
        }
        let o = item.as_obj().expect("spreadable object");
        let len = cx.length_of(item)?;
        check_grown_length(cx, out.next.saturating_add(len))?;
        if !out.species && fast_concat_item(cx, out.obj, o, len)? {
            out.next += len;
            continue;
        }
        out.copy_from(cx, o, 0..len)?;
    }
    out.finish(cx)
}

fn join(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    // An array that contains itself joins as the empty string.
    if cx.vm.join_stack.contains(&o) {
        return Ok(cx.vm.new_string(""));
    }
    let len = cx.length_of(obj)?;
    let sep = arg(args, 0);
    let sep = if sep.is_undefined() {
        None
    } else {
        let id = cx.to_str_id(sep)?;
        cx.root(JsValue::from_str_id(id));
        Some(id)
    };
    if let Some(fast) = fast_join(cx, o, len, sep)? {
        return Ok(fast);
    }
    join_with(cx, o, obj, len, sep, None, &[])
}

/// `Array.prototype.toLocaleString`: each element's own `toLocaleString(locales, options)`,
/// joined with commas.
fn to_locale_string(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    if cx.vm.join_stack.contains(&o) {
        return Ok(cx.vm.new_string(""));
    }
    let len = cx.length_of(obj)?;
    let method = cx.vm.atoms.intern("toLocaleString");
    let fwd = [arg(args, 0), arg(args, 1)];
    join_with(cx, o, obj, len, None, Some(method), &fwd)
}

/// Joins the elements of `obj`; with `method`, each is the string that
/// method of the element returns.
fn join_with(
    cx: &mut JsContext<'_>,
    o: ObjId,
    obj: JsValue,
    len: usize,
    sep: Option<crate::value::StrId>,
    method: Option<Atom>,
    call_args: &[JsValue],
) -> JsResult<JsValue> {
    cx.vm.join_stack.push(o);
    let mut out = crate::wtf16::Utf16Builder::new();
    let mut result = Ok(());
    for i in 0..len {
        if i > 0 {
            match sep {
                Some(id) => out.push_js_str(cx.vm.js_str(id)),
                None => out.push_str(","),
            }
        }
        let piece = join_piece(cx, obj, i, out.approx_bytes(), method, call_args);
        match piece {
            Ok(Some(id)) => out.push_js_str(cx.vm.js_str(id)),
            Ok(None) => {}
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    cx.vm.join_stack.pop();
    result?;
    Ok(out.finish_value(cx.vm))
}

/// Element `i` as `join` shows it, with `built` bytes joined so far.
fn join_piece(
    cx: &mut JsContext<'_>,
    obj: JsValue,
    i: usize,
    built: usize,
    method: Option<Atom>,
    call_args: &[JsValue],
) -> JsResult<Option<crate::value::StrId>> {
    cx.vm.tick()?;
    cx.vm.check_string_len(built)?;
    let v = cx.get_index(obj, i)?;
    if v.is_nullish() {
        return Ok(None);
    }
    let id = match method {
        Some(name) => {
            let r = cx.with_temp_roots(|cx| {
                cx.root(v);
                let f = cx.get_v(v, name)?;
                cx.call(f, v, call_args)
            })?;
            cx.to_str_id(r)?
        }
        None => cx.to_str_id(v)?,
    };
    Ok(Some(id))
}

fn reverse(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    if !cx.vm.has_proxy_in_chain(o) {
        let guarded = cx.vm.index_guards && {
            let old = cx.vm.dense_elements(o).map_or(0, Vec::len);
            cx.vm.proto_guards_index(o, 0, old)
        };
        if let Some(elements) = cx.vm.dense_elements_mut(o).filter(|e| !guarded && !has_holes(e)) { elements.reverse(); return Ok(obj); }
    }
    let len = cx.length_of(obj)?;
    for lower in 0..len / 2 {
        cx.vm.tick()?;
        let mark = cx.root_mark();
        let upper = len - 1 - lower;
        let a = get_present(cx, o, lower)?.map(|v| cx.root(v));
        let b = get_present(cx, o, upper)?.map(|v| cx.root(v));
        match (a, b) {
            (Some(a), Some(b)) => { set_index(cx, obj, lower, b)?; set_index(cx, obj, upper, a)?; }
            (Some(a), None) => { delete_index(cx, o, lower)?; set_index(cx, obj, upper, a)?; }
            (None, Some(b)) => { set_index(cx, obj, lower, b)?; delete_index(cx, o, upper)?; }
            (None, None) => {}
        }
        cx.root_reset(mark);
    }
    Ok(obj)
}

pub(super) fn includes(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    search(cx, this, args, Search::Includes)
}

fn search(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], method: Search) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    let back = method == Search::LastIndexOf;
    let includes = method == Search::Includes;
    let miss = if includes { JsValue::FALSE } else { JsValue::from_i32(-1) };
    let hit = |i: usize| if includes { JsValue::TRUE } else { JsValue::number(i as f64) };
    if len == 0 {
        return Ok(miss);
    }
    let mut remaining = if back {
        let from = if args.len() > 1 {
            let n = cx.to_integer(args[1])?;
            if n < 0.0 { len as f64 + n } else { n.min(len as f64 - 1.0) }
        } else {
            len as f64 - 1.0
        };
        if from < 0.0 {
            return Ok(miss);
        }
        0..from as usize + 1
    } else {
        relative_index(cx, arg(args, 1), len, 0)?..len
    };
    let target = arg(args, 0);
    if let Some(i) = fast_search(cx, o, len, target, method, &mut remaining)? {
        return Ok(hit(i));
    }
    while let Some(i) = if back { remaining.next_back() } else { remaining.next() } {
        cx.vm.tick()?;
        // includes reads holes as undefined; indexOf and lastIndexOf skip missing properties.
        if !includes && !has_index(cx, o, i)? {
            continue;
        }
        let value = cx.get_index(obj, i)?;
        let equal = if includes { cx.vm.same_value_zero(value, target) } else { cx.vm.strict_equals(value, target) };
        if equal {
            return Ok(hit(i));
        }
    }
    Ok(miss)
}

fn fill(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    let start = relative_index(cx, arg(args, 1), len, 0)?;
    let end = relative_index(cx, arg(args, 2), len, len)?;
    let val = arg(args, 0);
    if fast_fill(cx, o, len, start, end, val)? {
        return Ok(obj);
    }
    for i in start..end.max(start) {
        cx.vm.tick()?;
        set_index(cx, obj, i, val)?;
    }
    Ok(obj)
}

pub(super) fn sort(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let compare = arg(args, 0);
    if !compare.is_undefined() && !cx.vm.is_callable(compare) {
        return Err(cx.vm.type_error("The comparison function must be either a function or undefined"));
    }
    let (o, obj) = this_object(cx, this)?;
    let len = cx.length_of(obj)?;
    // Collect the present elements; `undefined` sorts last, holes after it.
    let (mut items, undefined_count) = match fast_sort_collect(cx, o, len)? {
        Some(pair) => pair,
        None => {
            let mut items = Vec::new();
            let mut undefined_count = 0;
            for i in 0..len {
                cx.vm.tick()?;
                if let Some(v) = get_present(cx, o, i)? {
                    if v.is_undefined() { undefined_count += 1; } else { items.push(cx.root(v)); }
                }
            }
            (items, undefined_count)
        }
    };
    if compare.is_undefined() {
        if !fast_sort_default(cx, &mut items)? {
            let mut keyed = Vec::with_capacity(items.len());
            for &v in &items {
                let key = cx.to_str_id(v)?;
                cx.root(JsValue::from_str_id(key));
                keyed.push((key, v));
            }
            cx.vm.charge_fuel((keyed.len().saturating_mul(16) / 64 + 1) as u64)?;
            let heap = &cx.vm.heap;
            keyed.sort_by(|a, b| heap.js_str(a.0).cmp_utf16(heap.js_str(b.0)));
            items = keyed.into_iter().map(|(_, v)| v).collect();
        }
    } else {
        let mut less = |cx: &mut JsContext<'_>, a: JsValue, b: JsValue| -> JsResult<bool> {
            let r = cx.call(compare, JsValue::UNDEFINED, &[a, b])?;
            Ok(cx.to_number(r)? < 0.0)
        };
        merge_sort(cx, &mut items, &mut less)?;
    }
    if fast_sort_writeback(cx, o, len, &items, undefined_count) {
        return Ok(obj);
    }
    let sorted = items.len();
    for (i, v) in items.into_iter().enumerate() { set_index(cx, obj, i, v)?; }
    for i in sorted..sorted + undefined_count { set_index(cx, obj, i, JsValue::UNDEFINED)?; }
    for i in sorted + undefined_count..len { cx.vm.tick()?; delete_index(cx, o, i)?; }
    Ok(obj)
}

fn to_string(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let join_fn = cx.get_v(this, Atom::JOIN)?;
    if cx.vm.is_callable(join_fn) {
        cx.call(join_fn, this, &[])
    } else {
        super::object::to_string(cx, this, &[])
    }
}

pub(super) fn actual_index(cx: &mut JsContext<'_>, arg: JsValue, len: usize) -> JsResult<Option<usize>> {
    let relative = cx.to_integer(arg)?;
    let i = if relative < 0.0 { len as f64 + relative } else { relative };
    Ok((i >= 0.0 && i < len as f64).then_some(i as usize))
}

impl JsContext<'_> {
    /// The value a write of `key` stores: an array's `length` becomes the
    /// u32 it names, or a RangeError (`ArraySetLength`, which converts the
    /// value twice).
    pub fn array_length_value(&mut self, obj: ObjId, key: Atom, val: JsValue) -> JsResult<JsValue> {
        if key != Atom::LENGTH || !matches!(self.vm.heap.obj(obj).kind, ObjectKind::Array(_)) {
            return Ok(val);
        }
        if val.is_object() {
            self.to_number(val)?;
        }
        let n = self.to_number(val)?;
        if !(0.0..=4294967295.0).contains(&n) || n.fract() != 0.0 {
            return Err(self.vm.range_error("Invalid array length"));
        }
        Ok(JsValue::number(n))
    }

    /// `[[Set]]` on the receiver's own writable data property `key`.
    pub(crate) fn store_own(&mut self, obj: ObjId, key: Atom, val: JsValue, flags: PropFlags) -> JsResult<bool> {
        let stored = self.array_length_value(obj, key, val)?;
        if key == Atom::LENGTH && val.is_object() {
            // The conversion ran script: a `length` it locked takes only
            // the value it has.
            if let Some((SlotValue::Data(old), now)) = self.vm.get_own(obj, key) {
                if !now.writable() {
                    return Ok(self.vm.same_value(old, stored));
                }
            }
        }
        Ok(self.vm.define_own(obj, key, SlotValue::Data(stored), flags))
    }
}

#[test]
fn empty_array_construction_checks_the_registered_callback() {
    let mut rt = crate::JsRuntime::new();
    let mut free = crate::jit::JitFreeList::default();
    let ctor = rt.vm.realm.array_ctor;
    let value = JsValue::from_obj(ctor);
    let array = rt.vm.jit_empty_array(value, &mut free).unwrap().as_obj().unwrap();
    assert_eq!(rt.vm.array_data(array).unwrap().len, 0);
    let ObjectKind::NativeFn { func, .. } = rt.vm.heap.obj(ctor).kind else { unreachable!() };
    rt.vm.natives[func.0 as usize] = |cx, _, _| Ok(JsValue::from_obj(cx.vm.realm.object_proto));
    let before = rt.heap_stats().objects;
    assert_eq!(rt.vm.jit_empty_array(value, &mut free), None);
    assert_eq!(rt.heap_stats().objects, before);
    assert_eq!(rt.eval("new Array() === Object.prototype", "array.js").unwrap(), JsValue::TRUE);
}
