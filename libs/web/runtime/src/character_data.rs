//! CharacterData offsets and counts are unsigned UTF-16 code-unit indices.
use crate::custom_elements_js::mutated;
use crate::js_host::{accessor, method, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["CharacterData"];
    accessor(
        vm,
        proto,
        "length",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                let data = h
                    .page
                    .dom
                    .character_data(n)
                    .ok_or_else(|| vm.type_error("Expected CharacterData"))?;
                Ok(JsValue::number(data.encode_utf16().count() as f64))
            })
        }),
        None,
    );
    method(vm, proto, "appendData", 1, |cx, t, a| {
        edit(cx, t, a, Operation::Append)
    });
    method(vm, proto, "insertData", 2, |cx, t, a| {
        edit(cx, t, a, Operation::Insert)
    });
    method(vm, proto, "substringData", 2, |cx, t, a| {
        edit(cx, t, a, Operation::Substring)
    });
    method(vm, proto, "deleteData", 2, |cx, t, a| {
        edit(cx, t, a, Operation::Delete)
    });
    method(vm, proto, "replaceData", 3, |cx, t, a| {
        edit(cx, t, a, Operation::Replace)
    });
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Append,
    Insert,
    Substring,
    Delete,
    Replace,
}

fn edit(cx: &mut JsContext, this: JsValue, a: &[JsValue], op: Operation) -> JsResult<JsValue> {
    use Operation::*;
    let n = with_host(cx, |vm, h| {
        let n = h.node(vm, this, HostClass::Node)?;
        if h.page.dom.character_data(n).is_none() {
            return Err(vm.type_error("Expected CharacterData"));
        }
        Ok(n)
    })?;
    let required = match op {
        Append => 1,
        Replace => 3,
        _ => 2,
    };
    if a.len() < required {
        return Err(cx.vm.type_error("Missing CharacterData argument"));
    }
    let offset = if op == Append {
        0
    } else {
        cx.to_uint32(a[0])? as usize
    };
    let count = if matches!(op, Replace | Delete | Substring) {
        cx.to_uint32(a[1])? as usize
    } else {
        0
    };
    let text = if matches!(op, Append | Insert | Replace) {
        Some(cx.to_string(a[required - 1])?)
    } else {
        None
    };
    let value = with_host(cx, |vm, h| {
        if op == Append {
            h.page
                .dom
                .append_character_data(n, text.as_deref().unwrap());
        } else {
            let data = h.page.dom.character_data(n).unwrap();
            let mut units: Vec<u16> = data.encode_utf16().collect();
            if offset > units.len() {
                return Err(h.dom_exception(
                    vm,
                    "IndexSizeError",
                    "Offset exceeds the length of the data",
                ));
            }
            let end = offset.saturating_add(count).min(units.len());
            if op == Substring {
                return Ok(vm.new_string(&String::from_utf16_lossy(&units[offset..end])));
            }
            crate::ranges::data_changed(h,n,offset,end-offset,text.as_deref().unwrap_or("").encode_utf16().count());
            units.splice(offset..end, text.as_deref().unwrap_or("").encode_utf16());
            h.page
                .dom
                .set_character_data(n, &String::from_utf16_lossy(&units));
        }
        Ok(JsValue::UNDEFINED)
    })?;
    if op == Substring {
        Ok(value)
    } else {
        mutated(cx, value)
    }
}
