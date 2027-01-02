#![cfg_attr(relax, relax(hot))]

use relax_api::relax_api;
use crate::base64;
use crate::function::*;
use crate::heap::*;
use crate::makepad_live_id::*;
use crate::native::*;
use crate::value::*;
use crate::*;

use std::collections::VecDeque;

/// Appends `bytes` with the same replacement behavior as
/// `String::from_utf8_lossy` without materializing an unbounded intermediate
/// string before the destination sink can apply its limit.
pub(crate) fn append_utf8_lossy<S: ScriptStringSink>(mut bytes: &[u8], out: &mut S) {
    while !bytes.is_empty() && !out.is_full() {
        match std::str::from_utf8(bytes) {
            Ok(valid) => {
                out.append_str(valid);
                break;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if valid_up_to != 0 {
                    let valid = std::str::from_utf8(&bytes[..valid_up_to])
                        .expect("UTF-8 errors report valid prefixes");
                    out.append_str(valid);
                    if out.is_full() {
                        break;
                    }
                }

                out.append_char('\u{FFFD}');
                if out.is_full() {
                    break;
                }

                let invalid_len = error.error_len().unwrap_or(bytes.len() - valid_up_to);
                bytes = &bytes[valid_up_to + invalid_len..];
            }
        }
    }
}

/// A Rust-held reference to a script array: a GC root while it lives (roots.rs).
#[relax_api(plain, run)]
#[derive(Debug)]
#[repr(C)]
pub struct ScriptArrayRef {
    pub(crate) roots: *const crate::roots::ScriptRoots,
    pub(crate) array: ScriptArray,
}

impl From<ScriptArrayRef> for ScriptValue {
    fn from(v: ScriptArrayRef) -> Self {
        ScriptValue::from_array(v.as_array())
    }
}

impl Clone for ScriptArrayRef {
    fn clone(&self) -> Self {
        crate::roots::script_root_retain(self.roots, crate::roots::ROOT_ARRAY, self.array.index);
        Self {
            roots: self.roots,
            array: self.array,
        }
    }
}

impl ScriptArrayRef {
    pub fn as_array(&self) -> ScriptArray {
        self.array
    }
}

impl Drop for ScriptArrayRef {
    fn drop(&mut self) {
        crate::roots::script_root_release(self.roots, crate::roots::ROOT_ARRAY, self.array.index);
    }
}

#[relax_api(plain, run)]
#[derive(Default, Clone, Copy)]
pub struct ScriptArrayTag(u64);

impl ScriptArrayTag {
    pub const ALLOCED: u64 = 0x2 << 40;
    pub const STATIC: u64 = 0x4 << 40;
    pub const DIRTY: u64 = 0x40 << 40;
    pub const FROZEN: u64 = 0x100 << 40;

    pub const REF_DATA_MASK: u64 = 0xFF_FFFF_FFFF;
    pub const REF_KIND_MASK: u64 = 0xF << 58;
    pub const REF_KIND_APPLY_TRANSFORM: u64 = 0x6 << 58;
    pub const IMMUTABLE_MASK: u64 = Self::FROZEN | Self::STATIC;

    pub fn is_alloced(&self) -> bool {
        return self.0 & Self::ALLOCED != 0;
    }

    pub fn set_apply_transform(&mut self, ni: NativeId) {
        self.0 &= !(Self::REF_DATA_MASK);
        self.0 &= !(Self::REF_KIND_MASK);
        self.0 |= (ni.index as u64) | Self::REF_KIND_APPLY_TRANSFORM;
    }

    pub fn as_apply_transform(&self) -> Option<NativeId> {
        if self.0 & Self::REF_KIND_MASK == Self::REF_KIND_APPLY_TRANSFORM {
            Some(NativeId {
                index: self.0 as u32,
            })
        } else {
            None
        }
    }

    pub fn is_apply_transform(&self) -> bool {
        self.0 & Self::REF_KIND_MASK == Self::REF_KIND_APPLY_TRANSFORM
    }

    pub fn set_alloced(&mut self) {
        self.0 |= Self::ALLOCED
    }

    pub fn clear(&mut self) {
        self.0 = 0;
    }

    pub fn freeze(&mut self) {
        self.0 |= Self::FROZEN
    }

    pub fn is_frozen(&self) -> bool {
        self.0 & Self::FROZEN != 0
    }

    pub fn set_static(&mut self) {
        self.0 |= Self::STATIC
    }

    pub fn is_static(&self) -> bool {
        self.0 & Self::STATIC != 0
    }

    #[inline(always)]
    pub fn is_immutable(&self) -> bool {
        self.0 & Self::IMMUTABLE_MASK != 0
    }

    pub fn set_dirty(&mut self) {
        self.0 |= Self::DIRTY
    }

    pub fn check_and_clear_dirty(&mut self) -> bool {
        if self.0 & Self::DIRTY != 0 {
            self.0 &= !Self::DIRTY;
            true
        } else {
            false
        }
    }
}

#[relax_api(handle, run)]
#[derive(PartialEq)]
pub enum ScriptArrayStorage {
    ScriptValue(VecDeque<ScriptValue>),
    F32(Vec<f32>),
    U32(Vec<u32>),
    U16(Vec<u16>),
    U8(Vec<u8>),
}

impl ScriptArrayStorage {
    pub fn script_values() -> Self { Self::ScriptValue(Default::default()) }

    /// Backing allocation retained by this storage, excluding the enum
    /// itself. The retained-heap estimate uses capacity instead of logical
    /// length so a cleared or sparsely written collection cannot hide
    /// already-reserved memory from the host's accounting boundary.
    pub(crate) fn retained_bytes(&self) -> usize {
        match self {
            Self::ScriptValue(values) => values
                .capacity()
                .saturating_mul(std::mem::size_of::<ScriptValue>()),
            Self::F32(values) => values.capacity().saturating_mul(4),
            Self::U32(values) => values.capacity().saturating_mul(4),
            Self::U16(values) => values.capacity().saturating_mul(2),
            Self::U8(values) => values.capacity(),
        }
    }

    pub(crate) fn allocation_element_bytes(&self) -> usize {
        match self {
            Self::ScriptValue(_) => std::mem::size_of::<ScriptValue>(),
            Self::F32(_) | Self::U32(_) => 4,
            Self::U16(_) => 2,
            Self::U8(_) => 1,
        }
    }

    pub(crate) fn try_reserve(&mut self, additional: usize) -> Result<(), std::collections::TryReserveError> {
        match self {
            Self::ScriptValue(v) => v.try_reserve(additional),
            Self::F32(v) => v.try_reserve(additional),
            Self::U32(v) => v.try_reserve(additional),
            Self::U16(v) => v.try_reserve(additional),
            Self::U8(v) => v.try_reserve(additional),
        }
    }

    pub fn clear(&mut self) {
        match self {
            Self::ScriptValue(v) => v.clear(),
            Self::F32(v) => v.clear(),
            Self::U32(v) => v.clear(),
            Self::U16(v) => v.clear(),
            Self::U8(v) => v.clear(),
        }
    }
    pub fn len(&self) -> usize {
        match self {
            Self::ScriptValue(v) => v.len(),
            Self::F32(v) => v.len(),
            Self::U32(v) => v.len(),
            Self::U16(v) => v.len(),
            Self::U8(v) => v.len(),
        }
    }
    pub fn index(&self, index: usize) -> Option<ScriptValue> {
        match self {
            Self::ScriptValue(v) => {
                if let Some(v) = v.get(index) {
                    (*v).into()
                } else {
                    None
                }
            }
            Self::F32(v) => {
                if let Some(v) = v.get(index) {
                    Some((*v).into())
                } else {
                    None
                }
            }
            Self::U32(v) => {
                if let Some(v) = v.get(index) {
                    Some((*v).into())
                } else {
                    None
                }
            }
            Self::U16(v) => {
                if let Some(v) = v.get(index) {
                    Some((*v).into())
                } else {
                    None
                }
            }
            Self::U8(v) => {
                if let Some(v) = v.get(index) {
                    Some((*v).into())
                } else {
                    None
                }
            }
        }
    }
    pub fn set_index(&mut self, index: usize, value: ScriptValue) {
        match self {
            Self::ScriptValue(v) => {
                if index >= v.len() {
                    v.resize(index + 1, NIL);
                }
                v[index] = value;
            }
            Self::F32(v) => {
                if index >= v.len() {
                    v.resize(index + 1, 0.0);
                }
                v[index] = value.as_f64().unwrap_or(0.0) as f32;
            }
            Self::U32(v) => {
                if index >= v.len() {
                    v.resize(index + 1, 0);
                }
                v[index] = value.as_f64().unwrap_or(0.0) as u32;
            }
            Self::U16(v) => {
                if index >= v.len() {
                    v.resize(index + 1, 0);
                }
                v[index] = value.as_f64().unwrap_or(0.0) as u16;
            }
            Self::U8(v) => {
                if index >= v.len() {
                    v.resize(index + 1, 0);
                }
                v[index] = value.as_f64().unwrap_or(0.0) as u8;
            }
        }
    }
    pub fn push(&mut self, value: ScriptValue) {
        match self {
            Self::ScriptValue(v) => v.push_back(value),
            Self::F32(v) => v.push(value.as_f64().unwrap_or(0.0) as f32),
            Self::U32(v) => v.push(value.as_f64().unwrap_or(0.0) as u32),
            Self::U16(v) => v.push(value.as_f64().unwrap_or(0.0) as u16),
            Self::U8(v) => v.push(value.as_f64().unwrap_or(0.0) as u8),
        }
    }
    pub fn pop(&mut self) -> Option<ScriptValue> {
        match self {
            Self::ScriptValue(v) => {
                if let Some(v) = v.pop_back() {
                    Some(v.into())
                } else {
                    None
                }
            }
            Self::F32(v) => {
                if let Some(v) = v.pop() {
                    Some(v.into())
                } else {
                    None
                }
            }
            Self::U32(v) => {
                if let Some(v) = v.pop() {
                    Some(v.into())
                } else {
                    None
                }
            }
            Self::U16(v) => {
                if let Some(v) = v.pop() {
                    Some(v.into())
                } else {
                    None
                }
            }
            Self::U8(v) => {
                if let Some(v) = v.pop() {
                    Some(v.into())
                } else {
                    None
                }
            }
        }
    }

    pub fn pop_front(&mut self) -> Option<ScriptValue> {
        match self {
            Self::ScriptValue(v) => {
                if let Some(v) = v.pop_front() {
                    Some(v.into())
                } else {
                    None
                }
            }
            Self::F32(v) => {
                if v.len() > 0 {
                    Some(v.remove(0).into())
                } else {
                    None
                }
            }
            Self::U32(v) => {
                if v.len() > 0 {
                    Some(v.remove(0).into())
                } else {
                    None
                }
            }
            Self::U16(v) => {
                if v.len() > 0 {
                    Some(v.remove(0).into())
                } else {
                    None
                }
            }
            Self::U8(v) => {
                if v.len() > 0 {
                    Some(v.remove(0).into())
                } else {
                    None
                }
            }
        }
    }
    pub fn remove(&mut self, index: usize) -> ScriptValue {
        match self {
            Self::ScriptValue(v) => {
                if let Some(value) = v.remove(index) {
                    value
                } else {
                    NIL
                }
            }
            Self::F32(v) => v.remove(index).into(),
            Self::U32(v) => v.remove(index).into(),
            Self::U16(v) => v.remove(index).into(),
            Self::U8(v) => v.remove(index).into(),
        }
    }
    pub fn to_string(&self, heap: &ScriptHeap, s: &mut String) {
        match self {
            Self::U8(bytes) => {
                let v = String::from_utf8_lossy(bytes);
                s.push_str(v.as_ref());
            }
            Self::ScriptValue(vec) => {
                for v in vec {
                    heap.cast_to_string(*v, s);
                }
            }
            Self::F32(v) => {
                for v in v {
                    if let Some(c) = std::char::from_u32(*v as _) {
                        s.push(c)
                    }
                }
            }
            Self::U32(v) => {
                for v in v {
                    if let Some(c) = std::char::from_u32(*v) {
                        s.push(c)
                    }
                }
            }
            Self::U16(v) => {
                for v in v {
                    if let Some(c) = std::char::from_u32(*v as _) {
                        s.push(c)
                    }
                }
            }
        }
    }

    /// Exact length for typed character arrays and ScriptValue arrays; a
    /// conservative bound for lossy UTF-8 byte arrays (each bad byte can
    /// become one three-byte replacement character).
    pub(crate) fn to_string_len_upper_bound(&self, heap: &ScriptHeap) -> usize {
        match self {
            Self::U8(bytes) => bytes.len().checked_mul(3).unwrap_or(usize::MAX),
            Self::ScriptValue(values) => values.iter().fold(0usize, |len, value| {
                len.checked_add(heap.cast_to_string_len(*value))
                    .unwrap_or(usize::MAX)
            }),
            Self::F32(values) => values.iter().fold(0usize, |len, value| {
                let char_len = std::char::from_u32(*value as u32).map_or(0, char::len_utf8);
                len.checked_add(char_len).unwrap_or(usize::MAX)
            }),
            Self::U32(values) => values.iter().fold(0usize, |len, value| {
                let char_len = std::char::from_u32(*value).map_or(0, char::len_utf8);
                len.checked_add(char_len).unwrap_or(usize::MAX)
            }),
            Self::U16(values) => values.iter().fold(0usize, |len, value| {
                let char_len = std::char::from_u32(*value as u32).map_or(0, char::len_utf8);
                len.checked_add(char_len).unwrap_or(usize::MAX)
            }),
        }
    }
}

#[relax_api(handle, run)]
pub struct ScriptArrayData {
    pub tag: ScriptArrayTag,
    pub storage: ScriptArrayStorage,
}

impl Default for ScriptArrayData {
    fn default() -> Self {
        Self {
            tag: ScriptArrayTag::default(),
            storage: ScriptArrayStorage::ScriptValue(Default::default()),
        }
    }
}

impl ScriptArrayData {
    pub fn add_type_methods(native: &mut ScriptNative, heap: &mut ScriptHeap) {
        native.add_type_method(
            heap,
            ScriptValueType::REDUX_ARRAY,
            id!(to_string),
            &[],
            |vm, args| {
                if let Some(arr) = script_value!(vm, args.self).as_array() {
                    let max_len = vm
                        .bx
                        .heap
                        .array_storage(arr)
                        .to_string_len_upper_bound(&vm.bx.heap);
                    return vm
                        .bx
                        .heap
                        .new_string_with_preflight(max_len, "converting an array to a string", |heap, s| {
                            heap.array_storage(arr).to_string(heap, s);
                        })
                        .into();
                }
                script_err_unexpected!(vm.bx.threads.cur_ref().trap, "unexpected array type")
            },
        );

        // bytes.to_base64() -> string (standard alphabet, padded); self must be a U8 byte array
        native.add_type_method(
            heap,
            ScriptValueType::REDUX_ARRAY,
            id!(to_base64),
            &[],
            |vm, args| {
                if let Some(arr) = script_value!(vm, args.self).as_array() {
                    let ScriptArrayStorage::U8(bytes) = vm.bx.heap.array_storage(arr) else {
                        return script_err_type_mismatch!(
                            vm.bx.threads.cur_ref().trap,
                            "to_base64 requires U8 byte array, got different array storage type"
                        );
                    };
                    let len = base64::encoded_len(bytes.len());
                    return vm
                        .bx
                        .heap
                        .new_string_with_preflight(len, "encoding base64", |heap, out| {
                            if let ScriptArrayStorage::U8(bytes) = heap.array_storage(arr) {
                                base64::encode_into(bytes, out);
                            }
                        });
                }
                script_err_unexpected!(
                    vm.bx.threads.cur_ref().trap,
                    "to_base64 called on non-array value"
                )
            },
        );

        native.add_type_method(heap, ScriptValueType::REDUX_ARRAY, id!(parse_json), &[], |vm, args|{
            if let Some(array) = script_value!(vm, args.self).as_array(){
                // Take json_parser out to avoid borrow conflict
                let mut json_parser = std::mem::take(&mut vm.bx.threads.cur().json_parser);
                let result = vm.bx.heap.temp_bounded_string_with(|heap, temp| {
                    let is_byte_array = match heap.array_storage(array) {
                        ScriptArrayStorage::U8(bytes) => {
                            append_utf8_lossy(bytes, temp);
                            true
                        }
                        _ => false,
                    };
                    if is_byte_array && !temp.is_full() {
                        json_parser.read_json(temp.as_str(), heap)
                    } else {
                        NIL // Error handled below
                    }
                });
                vm.bx.threads.cur().json_parser = json_parser;
                if result == NIL {
                    // Check if it was due to wrong storage type
                    let storage = vm.bx.heap.array_storage(array);
                    if !matches!(storage, ScriptArrayStorage::U8(_)) {
                        return script_err_type_mismatch!(vm.bx.threads.cur_ref().trap, "parse_json requires U8 byte array, got different array storage type");
                    }
                }
                return result.into()
            }
            script_err_unexpected!(vm.bx.threads.cur_ref().trap, "parse_json called on non-array value")
        });

        native.add_type_method(
            heap,
            ScriptValueType::REDUX_STRING,
            id!(parse_json),
            &[],
            |vm, args| {
                if let Some(arr) = script_value!(vm, args.self).as_array() {
                    // Take json_parser out to avoid borrow conflict
                    let mut json_parser = std::mem::take(&mut vm.bx.threads.cur().json_parser);
                    let max_len = vm
                        .bx
                        .heap
                        .array_storage(arr)
                        .to_string_len_upper_bound(&vm.bx.heap);
                    let result = vm.bx.heap.temp_string_with_preflight(
                        max_len,
                        "converting an array for JSON parsing",
                        |heap, temp| {
                        let storage = heap.array_storage(arr);
                        storage.to_string(heap, temp);
                        json_parser.read_json(temp, heap)
                        },
                    ).unwrap_or(NIL);
                    vm.bx.threads.cur().json_parser = json_parser;
                    return result;
                }
                script_err_unexpected!(
                    vm.bx.threads.cur_ref().trap,
                    "to_string called on non-array value"
                )
            },
        );

        native.add_type_method(
            heap,
            ScriptValueType::REDUX_ARRAY,
            id!(push),
            &[],
            |vm, args| {
                if let Some(sself) = script_value!(vm, args.self).as_array() {
                    let trap = vm.bx.threads.cur().trap.pass();
                    vm.bx.heap.array_push_vec(sself, args, trap);
                    return NIL;
                }
                script_err_unexpected!(
                    vm.bx.threads.cur_ref().trap,
                    "push called on non-array value"
                )
            },
        );

        native.add_type_method(
            heap,
            ScriptValueType::REDUX_ARRAY,
            id!(pop),
            &[],
            |vm, args| {
                if let Some(sself) = script_value!(vm, args.self).as_array() {
                    let trap = vm.bx.threads.cur().trap.pass();
                    return vm.bx.heap.array_pop(sself, trap);
                }
                script_err_unexpected!(
                    vm.bx.threads.cur_ref().trap,
                    "pop called on non-array value"
                )
            },
        );

        native.add_type_method(
            heap,
            ScriptValueType::REDUX_ARRAY,
            id!(clear),
            &[],
            |vm, args| {
                if let Some(sself) = script_value!(vm, args.self).as_array() {
                    let trap = vm.bx.threads.cur().trap.pass();
                    vm.bx.heap.array_clear(sself, trap);
                    return NIL;
                }
                script_err_unexpected!(
                    vm.bx.threads.cur_ref().trap,
                    "clear called on non-array value"
                )
            },
        );

        native.add_type_method(
            heap,
            ScriptValueType::REDUX_ARRAY,
            id!(len),
            &[],
            |vm, args| {
                if let Some(sself) = script_value!(vm, args.self).as_array() {
                    return vm.bx.heap.array_len(sself).into();
                }
                script_err_unexpected!(
                    vm.bx.threads.cur_ref().trap,
                    "len called on non-array value"
                )
            },
        );

        native.add_type_method(
            heap,
            ScriptValueType::REDUX_ARRAY,
            id!(remove),
            script_args!(index = NIL),
            |vm, args| {
                if let Some(sself) = script_value!(vm, args.self).as_array() {
                    let index = script_value!(vm, args.index);
                    let idx = index.as_index();
                    let trap = vm.bx.threads.cur().trap.pass();
                    return vm.bx.heap.array_remove(sself, idx, trap);
                }
                script_err_unexpected!(
                    vm.bx.threads.cur_ref().trap,
                    "remove called on non-array value"
                )
            },
        );

        native.add_type_method(
            heap,
            ScriptValueType::REDUX_ARRAY,
            id!(freeze),
            &[],
            |vm, args| {
                if let Some(sself) = script_value!(vm, args.self).as_array() {
                    vm.bx.heap.freeze_array(sself);
                    return sself.into();
                }
                script_err_unexpected!(
                    vm.bx.threads.cur_ref().trap,
                    "freeze called on non-array value"
                )
            },
        );

        native.add_type_method(
            heap,
            ScriptValueType::REDUX_ARRAY,
            id!(retain),
            script_args!(cb = NIL),
            |vm, args| {
                let (mut i, sself, cb, mut returned) = match vm.take_call_back() {
                    Some(([index, receiver, cb, _], ret)) => (usize::from(index), receiver.as_array().unwrap(), cb, Some(ret)),
                    None => {
                        let Some(sself) = script_value!(vm, args.self).as_array() else {
                            return script_err_not_impl!(vm.bx.threads.cur_ref().trap, "retain called on non-array value");
                        };
                        (0, sself, script_value!(vm, args.cb), None)
                    }
                };
                loop {
                    let ret = if let Some(ret) = returned.take() {
                        ret
                    } else {
                        if i >= vm.bx.heap.array_len(sself) { return NIL; }
                        let item = script_array_index!(vm, sself[i]);
                        let Some(ret) = vm.call_back(cb, &[item], [i.into(), sself.into(), cb, NIL]) else { return NIL };
                        ret
                    };
                    if vm.bx.heap.allocation_error_pending { return NIL; }
                    if ret.is_err() { return ret; }
                    if vm.bx.heap.cast_to_bool(ret) {
                        i += 1;
                    } else {
                        let trap = vm.bx.threads.cur().trap.pass();
                        vm.bx.heap.array_remove(sself, i, trap);
                    }
                }
            },
        );

        // Iterator-style methods, as Rust's: `xs.map(f)` and `xs.filter(f)`
        // make a new array, `xs.find(f)` gives the first item `f` accepts (or
        // nil), `xs.any(f)` / `xs.all(f)` a bool, `xs.sum()` the numbers'
        // sum. `f` is called with each item, in order.
        for (name, kind) in [
            (id!(map), IterKind::Map),
            (id!(filter), IterKind::Filter),
            (id!(find), IterKind::Find),
            (id!(any), IterKind::Any),
            (id!(all), IterKind::All),
        ] {
            native.add_type_method(heap, ScriptValueType::REDUX_ARRAY, name, script_args!(f = NIL), move |vm, args| {
                let (mut i, out, sself, f, mut returned) = match vm.take_call_back() {
                    Some(([index, saved, receiver, last], ret)) => {
                        // Find keeps the original item in place of an output array.
                        // Filter needs both, so only filter reads f again.
                        let (item, f) = match kind {
                            IterKind::Find => (saved, last),
                            IterKind::Filter => (last, script_value!(vm, args.f)),
                            _ => (NIL, last),
                        };
                        let out = match kind {
                            IterKind::Map | IterKind::Filter => saved.as_array(),
                            _ => None,
                        };
                        (usize::from(index), out, receiver.as_array().unwrap(), f, Some((item, ret)))
                    }
                    None => {
                        let Some(sself) = script_value!(vm, args.self).as_array() else {
                            return script_err_unexpected!(vm.bx.threads.cur_ref().trap, "{} called on non-array value", name);
                        };
                        let f = script_value!(vm, args.f);
                        let out = match kind {
                            IterKind::Map | IterKind::Filter => {
                                let out = vm.bx.heap.new_array();
                                if vm.bx.heap.allocation_error_pending { return NIL; }
                                Some(out)
                            }
                            _ => None,
                        };
                        (0, out, sself, f, None)
                    }
                };
                loop {
                    let (value, ret) = if let Some(pair) = returned.take() {
                        pair
                    } else {
                        if i >= vm.bx.heap.array_len(sself) { break; }
                        let value = script_array_index!(vm, sself[i]);
                        // The callback can mutate the input. Filter and find use the item it received.
                        let (saved, last) = match kind {
                            IterKind::Find => (value, f),
                            IterKind::Filter => (out.unwrap().into(), value),
                            _ => (out.map_or(NIL, Into::into), f),
                        };
                        let keep = [i.into(), saved, sself.into(), last];
                        let Some(ret) = vm.call_back(f, &[value], keep) else { return NIL };
                        (value, ret)
                    };
                    if vm.bx.heap.allocation_error_pending { return NIL; }
                    if ret.is_err() {
                        return ret;
                    }
                    let trap = vm.bx.threads.cur().trap.pass();
                    match kind {
                        IterKind::Map => vm.bx.heap.array_push(out.unwrap(), ret, trap),
                        IterKind::Filter => {
                            if vm.bx.heap.cast_to_bool(ret) {
                                vm.bx.heap.array_push(out.unwrap(), value, trap)
                            }
                        }
                        IterKind::Find => {
                            if vm.bx.heap.cast_to_bool(ret) {
                                return value;
                            }
                        }
                        IterKind::Any => {
                            if vm.bx.heap.cast_to_bool(ret) {
                                return true.into();
                            }
                        }
                        IterKind::All => {
                            if !vm.bx.heap.cast_to_bool(ret) {
                                return false.into();
                            }
                        }
                    }
                    if vm.bx.heap.memory_refusal_pending() { return NIL; }
                    i += 1;
                }
                match kind {
                    IterKind::Map | IterKind::Filter => out.unwrap().into(),
                    IterKind::Find => NIL,
                    IterKind::Any => false.into(),
                    IterKind::All => true.into(),
                }
            });
        }

        native.add_type_method(heap, ScriptValueType::REDUX_ARRAY, id!(sum), &[], |vm, args| {
            let Some(sself) = script_value!(vm, args.self).as_array() else {
                return script_err_unexpected!(vm.bx.threads.cur_ref().trap, "sum called on non-array value");
            };
            let ip = vm.bx.threads.cur_ref().trap.ip;
            let mut total = 0.0;
            for i in 0..vm.bx.heap.array_len(sself) {
                let value = script_array_index!(vm, sself[i]);
                total += vm.bx.heap.cast_to_f64(value, ip);
            }
            total.into()
        });
    }

    pub fn clear(&mut self) {
        self.storage.clear();
        self.tag.clear()
    }

    pub fn is_value_array(&self) -> bool {
        if let ScriptArrayStorage::ScriptValue(_) = &self.storage {
            true
        } else {
            false
        }
    }
}

/// What an iterator-style array method does with each answer of its function.
#[derive(Clone, Copy)]
enum IterKind {
    Map,
    Filter,
    Find,
    Any,
    All,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_utf8_lossy_matches_std() {
        for bytes in [
            b"valid".as_slice(),
            b"prefix\xFFsuffix".as_slice(),
            b"\xF0\x9F\x92".as_slice(),
            b"\xC3\xA9\xFF\x80".as_slice(),
        ] {
            let mut out = String::new();
            append_utf8_lossy(bytes, &mut out);
            assert_eq!(out, String::from_utf8_lossy(bytes).as_ref());
        }
    }
}
