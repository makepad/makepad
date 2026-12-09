//! Synchronous iterator intrinsics and the shared iterator protocol.
use super::{methods, MethodDef};
use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::object::{ArrayIterData, IterKind, ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let identity = vm.new_native_fn("[Symbol.iterator]", 0, |_, this, _| Ok(this), false);
    vm.define_value(vm.realm.iterator_proto, Atom::SYM_ITERATOR, JsValue::from_obj(identity), PropFlags::HIDDEN);
    let values = vm.new_native_fn("values", 0, values, false);
    vm.realm.array_values = values;
    let key = vm.atoms.intern("values");
    vm.define_value(vm.realm.array_proto, key, JsValue::from_obj(values), PropFlags::HIDDEN);
    vm.define_value(vm.realm.array_proto, Atom::SYM_ITERATOR, JsValue::from_obj(values), PropFlags::HIDDEN);
    let proto = vm.realm.array_proto;
    methods(vm, proto, &[("keys", 0, keys), ("entries", 0, entries)]);
    let chars = vm.new_native_fn("[Symbol.iterator]", 0, string_iter, false);
    vm.define_value(vm.realm.string_proto, Atom::SYM_ITERATOR, JsValue::from_obj(chars), PropFlags::HIDDEN);
    let protos: [(ObjId, &str, MethodDef); 2] = [
        (vm.realm.array_iter_proto, "Array Iterator", ("next", 0, array_next)),
        (vm.realm.string_iter_proto, "String Iterator", ("next", 0, string_next)),
    ];
    for (proto, name, next) in protos {
        methods(vm, proto, &[next]);
        let name = vm.new_string(name);
        vm.define_value(proto, Atom::SYM_TO_STRING_TAG, name, PropFlags(PropFlags::CONFIGURABLE));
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
    let target = Some(cx.to_object(this)?);
    let proto = cx.vm.realm.array_iter_proto;
    let iter = ObjectKind::ArrayIterator(Box::new(ArrayIterData { target, index: 0, kind }));
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), iter)))
}

fn values(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    array_iter(cx, this, IterKind::Values)
}

fn keys(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    array_iter(cx, this, IterKind::Keys)
}

fn entries(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    array_iter(cx, this, IterKind::Entries)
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
        let object = cx.call(method, value, &[])?;
        if !object.is_object() { return Err(cx.vm.type_error("Iterator method must return an object")); }
        cx.root(object);
        let next = cx.get_v(object, Atom::NEXT)?;
        Ok(Self { object, next: cx.root(next) })
    }

    pub fn step(self, cx: &mut JsContext<'_>) -> JsResult<Option<JsValue>> {
        cx.vm.tick()?;
        let item = cx.call(self.next, self.object, &[])?;
        if !item.is_object() { return Err(cx.vm.type_error("Iterator result must be an object")); }
        let mark = cx.root_mark();
        cx.root(item);
        let read = cx.get_v(item, Atom::DONE).and_then(|done| {
            if cx.vm.truthy(done) { Ok(None) } else { cx.get_v(item, Atom::VALUE).map(Some) }
        });
        cx.root_reset(mark);
        read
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

pub(crate) fn consume(
    cx: &mut JsContext<'_>, value: JsValue, method: JsValue,
    mut visit: impl FnMut(&mut JsContext<'_>, JsValue, usize) -> JsResult<()>,
) -> JsResult<()> {
    let mark = cx.root_mark();
    let consumed = (|| {
        let iter = IteratorRecord::from_method(cx, value, method)?;
        let mut i = 0;
        while let Some(value) = iter.step(cx)? {
            let value_mark = cx.root_mark();
            cx.root(value);
            let visited = visit(cx, value, i);
            cx.root_reset(value_mark);
            if let Err(JsException::Thrown(error)) = visited {
                cx.root(error);
                close(cx, iter.object, true)?;
            }
            visited?;
            i += 1;
        }
        Ok(())
    })();
    cx.root_reset(mark);
    consumed
}
