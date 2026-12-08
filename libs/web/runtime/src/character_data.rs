//! CharacterData offsets and counts are unsigned UTF-16 code-unit indices.
//! Preserves unpaired UTF-16 surrogates via `Documents::utf16_cdata`.
use crate::custom_elements_js::mutated;
use crate::js_host::{accessor, method, own, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_dom::NodeId;

pub(crate) fn units_of(h: &WebHost, n: NodeId) -> Option<Vec<u16>> {
    if let Some(u) = h.documents.utf16_cdata.get(&n) {
        return Some(u.clone());
    }
    h.page.dom.character_data(n).map(|s| s.encode_utf16().collect())
}

pub(crate) fn store_units(h: &mut WebHost, n: NodeId, units: Vec<u16>) {
    match String::from_utf16(&units) {
        Ok(s) => {
            h.documents.utf16_cdata.remove(&n);
            h.page.dom.set_character_data(n, &s);
        }
        Err(_) => {
            let lossy = String::from_utf16_lossy(&units);
            h.documents.utf16_cdata.insert(n, units);
            h.page.dom.set_character_data(n, &lossy);
        }
    }
}

pub(crate) fn js_val_to_utf16(cx: &mut JsContext, v: JsValue, lossy: &str) -> JsResult<Vec<u16>> {
    if !lossy.contains('\u{FFFD}') {
        return Ok(lossy.encode_utf16().collect());
    }
    let s_val = if v.as_str_id().is_some() {
        v
    } else {
        let ctor = own(cx.vm, cx.vm.realm.string_proto, "constructor");
        cx.call(ctor, JsValue::UNDEFINED, &[v])?
    };
    let mark = cx.root_mark();
    cx.root(s_val);
    let len_v = cx.get_named(s_val, "length")?;
    let len = cx.to_uint32(len_v)? as usize;
    let char_code_at = own(cx.vm, cx.vm.realm.string_proto, "charCodeAt");
    cx.root(char_code_at);
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let cu = cx.call(char_code_at, s_val, &[JsValue::number(i as f64)])?;
        out.push(cu.as_number().unwrap_or(0.0) as u16);
    }
    cx.root_reset(mark);
    Ok(out)
}

pub(crate) fn utf16_to_js(cx: &mut JsContext, units: &[u16]) -> JsResult<JsValue> {
    if let Ok(s) = String::from_utf16(units) {
        return Ok(cx.vm.new_string(&s));
    }
    let ctor = own(cx.vm, cx.vm.realm.string_proto, "constructor");
    let from_cc = cx.get_named(ctor, "fromCharCode")?;
    let mark = cx.root_mark();
    cx.root(from_cc);
    if units.len() <= 2048 {
        let args: Vec<JsValue> = units.iter().map(|&u| JsValue::number(f64::from(u))).collect();
        let res = cx.call(from_cc, ctor, &args);
        cx.root_reset(mark);
        return res;
    }
    let concat = own(cx.vm, cx.vm.realm.string_proto, "concat");
    cx.root(concat);
    let mut acc = cx.vm.new_string("");
    for chunk in units.chunks(2048) {
        let args: Vec<JsValue> = chunk.iter().map(|&u| JsValue::number(f64::from(u))).collect();
        let part = cx.call(from_cc, ctor, &args)?;
        cx.root(acc);
        cx.root(part);
        acc = cx.call(concat, acc, &[part])?;
    }
    cx.root_reset(mark);
    Ok(acc)
}

pub(crate) fn read_cdata_js(cx: &mut JsContext, n: NodeId) -> JsResult<Option<JsValue>> {
    let exact = with_host(cx, |vm, h| {
        if let Some(u) = h.documents.utf16_cdata.get(&n) {
            return Ok(Some(Err(u.clone())));
        }
        Ok(h.page.dom.character_data(n).map(|s| Ok(vm.new_string(s))))
    })?;
    match exact {
        None => Ok(None),
        Some(Ok(v)) => Ok(Some(v)),
        Some(Err(u)) => Ok(Some(utf16_to_js(cx, &u)?)),
    }
}

pub(crate) fn write_cdata_js(cx: &mut JsContext, n: NodeId, raw: JsValue, lossy: &str) -> JsResult<()> {
    if !lossy.contains('\u{FFFD}') {
        return with_host(cx, |_, h| {
            h.documents.utf16_cdata.remove(&n);
            crate::ranges::set_data(h, n, lossy);
            Ok(())
        });
    }
    let units = js_val_to_utf16(cx, raw, lossy)?;
    with_host(cx, |_, h| {
        let old_len = units_of(h, n).map_or(0, |u| u.len());
        crate::ranges::data_changed(h, n, 0, old_len, units.len());
        store_units(h, n, units);
        Ok(())
    })
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["CharacterData"];
    accessor(
        vm,
        proto,
        "length",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                if let Some(u) = h.documents.utf16_cdata.get(&n) {
                    return Ok(JsValue::number(u.len() as f64));
                }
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
    method(vm, proto, "appendData", 1, |cx, t, a| edit(cx, t, a, Operation::Append));
    method(vm, proto, "insertData", 2, |cx, t, a| edit(cx, t, a, Operation::Insert));
    method(vm, proto, "substringData", 2, |cx, t, a| edit(cx, t, a, Operation::Substring));
    method(vm, proto, "deleteData", 2, |cx, t, a| edit(cx, t, a, Operation::Delete));
    method(vm, proto, "replaceData", 3, |cx, t, a| edit(cx, t, a, Operation::Replace));
    accessor(
        vm,
        h.protos["Text"],
        "wholeText",
        Some(|cx, t, _| {
            let units = with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                if !matches!(h.page.dom.node(n).map(|v| &v.data), Some(makepad_web_dom::NodeData::Text(_))) {
                    return Err(vm.type_error("Expected Text"));
                }
                let mut start = n;
                while let Some(prev) = h.page.dom.prev_sibling(start) {
                    if matches!(h.page.dom.node(prev).map(|v| &v.data), Some(makepad_web_dom::NodeData::Text(_))) {
                        start = prev;
                    } else {
                        break;
                    }
                }
                let mut out: Vec<u16> = Vec::new();
                let mut cur = Some(start);
                while let Some(id) = cur {
                    if matches!(h.page.dom.node(id).map(|v| &v.data), Some(makepad_web_dom::NodeData::Text(_))) {
                        if let Some(u) = units_of(h, id) { out.extend_from_slice(&u); }
                        cur = h.page.dom.next_sibling(id);
                    } else {
                        break;
                    }
                }
                Ok(out)
            })?;
            utf16_to_js(cx, &units)
        }),
        None,
    );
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
    let offset = if op == Append { 0 } else { cx.to_uint32(a[0])? as usize };
    let count = if matches!(op, Replace | Delete | Substring) { cx.to_uint32(a[1])? as usize } else { 0 };
    let text_units = if matches!(op, Append | Insert | Replace) {
        let raw = a[required - 1];
        let lossy = cx.to_string(raw)?.to_string();
        Some(js_val_to_utf16(cx, raw, &lossy)?)
    } else {
        None
    };
    let sub_units = with_host(cx, |vm, h| {
        if op == Append {
            let add = text_units.as_deref().unwrap();
            let mut units = units_of(h, n).unwrap_or_default();
            units.extend_from_slice(add);
            store_units(h, n, units);
            return Ok(None);
        }
        let mut units = units_of(h, n).unwrap_or_default();
        if offset > units.len() {
            return Err(h.dom_exception(vm, "IndexSizeError", "Offset exceeds the length of the data"));
        }
        let end = offset.saturating_add(count).min(units.len());
        if op == Substring {
            return Ok(Some(units[offset..end].to_vec()));
        }
        let add = text_units.as_deref().unwrap_or(&[]);
        crate::ranges::data_changed(h, n, offset, end - offset, add.len());
        units.splice(offset..end, add.iter().copied());
        store_units(h, n, units);
        Ok(None)
    })?;
    if let Some(sub) = sub_units {
        utf16_to_js(cx, &sub)
    } else {
        mutated(cx, JsValue::UNDEFINED)
    }
}
