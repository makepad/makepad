//! Synchronous iterator intrinsics and the shared iterator protocol.
use super::{methods, MethodDef};
use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::object::{ArrayIterData, IterKind, ObjectKind, PropFlags, SlotValue};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let identity = vm.new_native_fn("[Symbol.iterator]", 0, |_, this, _| Ok(this), false);
    vm.define_value(vm.realm.iterator_proto, Atom::SYM_ITERATOR, JsValue::from_obj(identity), PropFlags::HIDDEN);
    let values = vm.new_native_fn("values", 0, |cx, this, _| array_iter(cx, this, IterKind::Values), false);
    vm.realm.array_values = values;
    let key = vm.atoms.intern("values");
    vm.define_value(vm.realm.array_proto, key, JsValue::from_obj(values), PropFlags::HIDDEN);
    vm.define_value(vm.realm.array_proto, Atom::SYM_ITERATOR, JsValue::from_obj(values), PropFlags::HIDDEN);
    let proto = vm.realm.array_proto;
    methods(vm, proto, &[
        ("keys", 0, |cx, this, _| array_iter(cx, this, IterKind::Keys)),
        ("entries", 0, |cx, this, _| array_iter(cx, this, IterKind::Entries)),
    ]);
    let chars = vm.new_native_fn("[Symbol.iterator]", 0, string_iter, false);
    vm.define_value(vm.realm.string_proto, Atom::SYM_ITERATOR, JsValue::from_obj(chars), PropFlags::HIDDEN);
    let protos: [(ObjId, &str, MethodDef); 2] = [
        (vm.realm.array_iter_proto, "Array Iterator", ("next", 0, array_next)),
        (vm.realm.string_iter_proto, "String Iterator", ("next", 0, string_next)),
    ];
    for (proto, name, next) in protos {
        methods(vm, proto, &[next]);
        vm.define_tag(proto, name);
    }
    super::iterator_helpers::install(vm);
}

pub(crate) fn result(vm: &mut Vm, value: JsValue, done: bool) -> JsValue {
    let obj = vm.new_object();
    vm.define_value(obj, Atom::VALUE, value, PropFlags::DEFAULT);
    vm.define_value(obj, Atom::DONE, JsValue::from_bool(done), PropFlags::DEFAULT);
    JsValue::from_obj(obj)
}

fn array_iter(cx: &mut JsContext<'_>, this: JsValue, kind: IterKind) -> JsResult<JsValue> {
    let target = cx.to_object(this)?;
    Ok(cx.vm.new_array_iterator(target, kind))
}

fn array_next(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let iter = this.as_obj().ok_or_else(|| cx.vm.type_error("Incompatible array iterator receiver"))?;
    let ObjectKind::ArrayIterator(data) = &cx.vm.heap.obj(iter).kind else {
        return Err(cx.vm.type_error("Incompatible array iterator receiver"));
    };
    let Some(target) = data.target else { return Ok(result(cx.vm, JsValue::UNDEFINED, true)) };
    let (index, kind) = (data.index, data.kind);
    let receiver = cx.root(JsValue::from_obj(target));
    let len = match super::typed_array::iterated_length(cx, target)? {
        Some(len) => len,
        None => cx.length_of(receiver)?,
    };
    let ObjectKind::ArrayIterator(data) = &mut cx.vm.heap.obj_mut(iter).kind else { unreachable!() };
    if index >= len {
        data.target = None;
        return Ok(result(cx.vm, JsValue::UNDEFINED, true));
    }
    data.index = index + 1;
    let i = JsValue::number(index as f64);
    let value = match kind {
        IterKind::Keys => i,
        IterKind::Values => cx.get_index(receiver, index)?,
        IterKind::Entries => {
            let item = cx.get_index(receiver, index)?;
            JsValue::from_obj(cx.vm.new_array(vec![i, item]))
        }
    };
    Ok(result(cx.vm, value, false))
}

fn string_iter(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if this.is_nullish() { return Err(cx.vm.type_error("String iterator requires a string")); }
    let string = cx.to_string_value(this)?.as_str_id().expect("string");
    let proto = cx.vm.realm.string_iter_proto;
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::StringIterator { string, byte_offset: 0 })))
}

fn string_next(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let iter = this.as_obj().ok_or_else(|| cx.vm.type_error("Incompatible string iterator receiver"))?;
    let ObjectKind::StringIterator { string, byte_offset } = cx.vm.heap.obj(iter).kind else {
        return Err(cx.vm.type_error("Incompatible string iterator receiver"));
    };
    if let Some(units) = cx.vm.heap.ill_formed.get(&string.0).cloned() {
        let Some(&hi) = units.get(byte_offset) else {
            return Ok(result(cx.vm, JsValue::UNDEFINED, true));
        };
        let step = if crate::wtf16::is_high_surrogate(hi)
            && units.get(byte_offset + 1).is_some_and(|&lo| crate::wtf16::is_low_surrogate(lo))
        { 2 } else { 1 };
        if let ObjectKind::StringIterator { byte_offset, .. } = &mut cx.vm.heap.obj_mut(iter).kind {
            *byte_offset += step;
        }
        let value = cx.vm.new_string_utf16(&units[byte_offset..byte_offset + step]);
        return Ok(result(cx.vm, value, false));
    }
    let Some(ch) = cx.vm.str_of(string)[byte_offset..].chars().next() else {
        return Ok(result(cx.vm, JsValue::UNDEFINED, true));
    };
    if let ObjectKind::StringIterator { byte_offset, .. } = &mut cx.vm.heap.obj_mut(iter).kind {
        *byte_offset += ch.len_utf8();
    }
    let value = if (ch as u32) < 128 {
        cx.vm.ascii_char_val(ch as u8)
    } else {
        cx.vm.new_string(ch.encode_utf8(&mut [0; 4]))
    };
    Ok(result(cx.vm, value, false))
}

#[derive(Clone, Copy)]
pub(crate) struct IteratorRecord {
    pub object: JsValue,
    pub next: JsValue,
}

impl IteratorRecord {
    /// Returns a record rooted until the caller restores its native root mark.
    pub fn from_method(cx: &mut JsContext<'_>, value: JsValue, method: JsValue) -> JsResult<Self> {
        // A borrowed values method also works on array-like objects. Keep
        // the iterator itself observable to a replaced next or return.
        let object = match cx.vm.plain_values(value, method) {
            Some(iter) => iter,
            None => cx.call(method, value, &[])?,
        };
        if !object.is_object() { return Err(cx.vm.type_error("Iterator method must return an object")); }
        cx.root(object);
        let next = cx.get_v(object, Atom::NEXT)?;
        Ok(Self { object, next: cx.root(next) })
    }

    // Consuming a built-in array iterator internally never exposes the
    // {value, done} object. Check the saved method and the live array each
    // time. A hole can run a prototype getter, so leave it to the full call.
    fn dense_array_step(self, vm: &mut Vm) -> Option<Option<JsValue>> {
        let next = self.next.as_obj()?;
        let ObjectKind::NativeFn { func, .. } = vm.heap.obj(next).kind else { return None };
        if !std::ptr::fn_addr_eq(vm.natives[func.0 as usize], array_next as crate::vm::NativeCallback)
            || vm.fn_realm(next) != vm.current_realm
            || vm.native_depth >= crate::vm::MAX_NATIVE_DEPTH || vm.native_stack_remaining() == 0
        { return None; }
        let iter = self.object.as_obj()?;
        let ObjectKind::ArrayIterator(data) = &vm.heap.obj(iter).kind else { return None };
        if data.kind != IterKind::Values { return None; }
        let array = vm.heap.array(data.target?)?;
        let value = if data.index >= array.len as usize {
            None
        } else {
            Some(array.elements.get(data.index).copied().filter(|v| !v.is_hole())?)
        };
        let ObjectKind::ArrayIterator(data) = &mut vm.heap.obj_mut(iter).kind else { unreachable!() };
        if value.is_some() { data.index += 1; } else { data.target = None; }
        vm.arm_pending_safepoint();
        Some(value)
    }

    pub fn step(self, cx: &mut JsContext<'_>) -> JsResult<Option<JsValue>> {
        cx.vm.tick()?;
        if let Some(value) = self.dense_array_step(cx.vm) { return Ok(value); }
        let item = cx.call(self.next, self.object, &[])?;
        if !item.is_object() { return Err(cx.vm.type_error("Iterator result must be an object")); }
        cx.with_temp_roots(|cx| {
            cx.root(item);
            let done = cx.get_v(item, Atom::DONE)?;
            if cx.vm.truthy(done) { Ok(None) } else { cx.get_v(item, Atom::VALUE).map(Some) }
        })
    }
}

impl Vm {
    fn new_array_iterator(&mut self, target: ObjId, kind: IterKind) -> JsValue {
        let data = ArrayIterData { target: Some(target), index: 0, kind };
        JsValue::from_obj(self.alloc_object(Some(self.realm.array_iter_proto), ObjectKind::ArrayIterator(Box::new(data))))
    }

    fn plain_values(&mut self, value: JsValue, method: JsValue) -> Option<JsValue> {
        if method != JsValue::from_obj(self.realm.array_values)
            || self.native_depth >= crate::vm::MAX_NATIVE_DEPTH || self.native_stack_remaining() == 0
        { return None; }
        let iter = self.new_array_iterator(value.as_obj()?, IterKind::Values);
        self.arm_pending_safepoint();
        Some(iter)
    }

    /// Only read data properties on the direct intrinsic prototypes. A
    /// modified next is captured once, and return sees the real iterator.
    pub fn plain_array_iterator(&mut self, source: JsValue) -> Option<(JsValue, JsValue)> {
        let array = self.heap.obj(source.as_obj()?);
        if !matches!(array.kind, ObjectKind::Array(_)) || array.proto() != Some(self.realm.array_proto)
            || self.heap.shapes.get(array.shape()).find(Atom::SYM_ITERATOR).is_some()
        { return None; }
        let (SlotValue::Data(method), _) = self.get_own(self.realm.array_proto, Atom::SYM_ITERATOR)? else { return None };
        let (SlotValue::Data(next), _) = self.get_own(self.realm.array_iter_proto, Atom::NEXT)? else { return None };
        Some((self.plain_values(source, method)?, next))
    }

    /// A native loop can step the same saved iterator as the interpreter.
    /// No tick or iterator mutation is committed on a miss.
    pub fn jit_iterator_next(&mut self, object: JsValue, next: JsValue, fuel: &mut u64) -> Option<Option<JsValue>> {
        if *fuel == 0 || self.atoms.unbilled_bytes != 0 || self.tick_heap_exceeded() { return None; }
        let value = IteratorRecord { object, next }.dense_array_step(self)?;
        *fuel -= 1;
        Some(value)
    }
}

pub(crate) fn close(cx: &mut JsContext<'_>, iter: JsValue, throwing: bool) -> JsResult<()> {
    let close_result = cx.get_v(iter, Atom::RETURN).and_then(|method| {
        if method.is_nullish() { return Ok(()); }
        let result = cx.call(method, iter, &[])?;
        if result.is_object() { Ok(()) } else { Err(cx.vm.type_error("Iterator return must return an object")) }
    });
    match close_result {
        Err(JsException::Thrown(_)) if throwing => Ok(()),
        other => other,
    }
}

impl JsContext<'_> {
    /// Every value `value[Symbol.iterator]()` yields (WebIDL "creating a
    /// sequence from an iterable"), or `None` when `value` is not an object
    /// with that method. The values stay rooted until the calling native
    /// returns.
    pub fn iterable_to_list(&mut self, value: JsValue) -> JsResult<Option<Vec<JsValue>>> {
        self.iterable_to_list_checked(value, |_, _| Ok(()))
    }

    /// Validate each member before advancing the iterator, closing on a conversion error.
    pub fn iterable_to_list_checked(&mut self, value: JsValue,
        mut check: impl FnMut(&mut Self, JsValue) -> JsResult<()>) -> JsResult<Option<Vec<JsValue>>> {
        if !value.is_object() { return Ok(None); }
        let method = self.get_v(value, Atom::SYM_ITERATOR)?;
        if method.is_nullish() { return Ok(None); }
        let iter = IteratorRecord::from_method(self, value, method)?;
        let mut list = Vec::new();
        while let Some(item) = iter.step(self)? {
            self.root(item);
            if let Err(error) = check(self, item) {
                if let JsException::Thrown(v) = error {
                    self.root(v);
                    close(self, iter.object, true)?;
                }
                return Err(error);
            }
            list.push(item);
        }
        Ok(Some(list))
    }
}

pub(crate) fn consume(
    cx: &mut JsContext<'_>, value: JsValue, method: JsValue,
    mut visit: impl FnMut(&mut JsContext<'_>, JsValue, usize) -> JsResult<()>,
) -> JsResult<()> {
    cx.with_temp_roots(|cx| {
        let iter = IteratorRecord::from_method(cx, value, method)?;
        let mut i = 0;
        while let Some(value) = iter.step(cx)? {
            let visited = cx.with_temp_roots(|cx| {
                cx.root(value);
                visit(cx, value, i)
            });
            if let Err(JsException::Thrown(error)) = visited {
                cx.root(error);
                close(cx, iter.object, true)?;
            }
            visited?;
            i += 1;
        }
        Ok(())
    })
}
