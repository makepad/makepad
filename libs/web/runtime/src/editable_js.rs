//! The script face of editing: `HTMLElement.prototype.{contentEditable, isContentEditable}`,
//! `Document.prototype.{designMode, execCommand, queryCommandSupported, queryCommandEnabled,
//! queryCommandState, queryCommandValue}` and `InputEvent.prototype.getTargetRanges()`.
use crate::editable::{self, editing_host, select};
use crate::js_host::{accessor, arg, field, method, own, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::ranges::{enter_selection, within_selection, LiveRange, Point};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};

/// A `StaticRange` over `r`.
pub(crate) fn static_range(vm: &mut Vm, h: &mut WebHost, r: LiveRange) -> JsValue {
    let slots = vec![h.wrap_node(vm, r.end.node), JsValue::number(r.end.offset as f64),
        h.wrap_node(vm, r.start.node), JsValue::number(r.start.offset as f64)];
    let proto = h.proto(vm, "StaticRange");
    h.alloc_with_proto(vm, HostClass::StaticRange, proto, 0, slots)
}

/// A command's name and value arguments.
fn command(cx: &mut JsContext, a: &[JsValue]) -> JsResult<(String, String)> {
    let name = cx.to_string(arg(a, 0))?.to_string();
    let value = if arg(a, 2).is_undefined() { String::new() } else { cx.to_string(arg(a, 2))?.to_string() };
    Ok((name, value))
}

/// Runs a command of the document `t` on that document's selection.
fn of_document(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut JsContext) -> JsResult<JsValue>) -> JsResult<JsValue> {
    let doc = with_host(cx, |vm, h| h.document_receiver(vm, t))?;
    within_selection(cx, doc, f)
}

/// Annotate native keyboard events during capture so script sees the input method's
/// processing code even on Enter. Synthetic events retain their constructor fields.
fn composing_key(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let ev = arg(a, 0);
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, ev, HostClass::Event)?;
    let live = &h.live_events[&id];
    if !live.trusted { return Ok(JsValue::UNDEFINED); }
    let target = live.path().first().map(|s| s.node);
    let composing = h.sub.edit.st.composition.is_some_and(|c| h.page.dom.resolve(c.host).is_some_and(|host|
        target.is_some_and(|n| h.page.dom.contains(host, n))));
    let obj = ev.as_obj().unwrap();
    field(vm, obj, "isComposing", JsValue::from_bool(composing));
    if composing {
        for key in ["keyCode", "which"] { field(vm, obj, key, JsValue::number(229.)); }
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let add = own(vm, h.proto(vm, "EventTarget"), "addEventListener");
    let window = JsValue::from_obj(vm.global);
    let listener = JsValue::from_obj(vm.new_native_fn("", 1, composing_key, false));
    for kind in ["keydown", "keyup", "keypress"] {
        let kind = vm.new_string(kind);
        JsContext::new(vm, Some(h)).call(add, window, &[kind, listener, JsValue::TRUE]).expect("install composition listener");
    }
    h.sub.edit.history_class = Some(vm.register_host_class("EditHistory"));
    crate::form_build::install(vm, h);
    h.sub.edit.ranges_key = Some(vm.atoms.new_private("InputEvent target ranges".into()));
    let he = h.bootstrap_root_proto("HTMLElement");
    accessor(vm, he, "contentEditable", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let v = h.page.dom.get_attr(n, "contenteditable").map(str::to_ascii_lowercase);
        let s = match v.as_deref() { Some("" | "true") => "true", Some("false") => "false", Some("plaintext-only") => "plaintext-only", _ => "inherit" };
        Ok(vm.new_string(s))
    })), Some(|cx, t, a| {
        let v = cx.to_string(arg(a, 0))?.to_ascii_lowercase();
        with_dom_node(cx, t, |vm, h, n| {
            match v.as_str() {
                "true" | "false" | "plaintext-only" => h.page.dom.set_attr(n, "contenteditable", &v),
                "inherit" => h.page.dom.remove_attr(n, "contenteditable"),
                _ => return Err(h.dom_exception(vm, "SyntaxError", "contentEditable takes true, false, plaintext-only or inherit")),
            }
            h.dirty.style = true;
            Ok(JsValue::UNDEFINED)
        })?;
        crate::custom_elements_js::mutated(cx, JsValue::UNDEFINED)
    }));
    accessor(vm, he, "isContentEditable", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
        Ok(JsValue::from_bool(h.is_in_active_doc(n) && editing_host(h, n).is_some()))
    })), None);
    let d = h.bootstrap_root_proto("Document");
    accessor(vm, d, "designMode", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        Ok(vm.new_string(if h.sub.edit.design_docs.contains(&doc) { "on" } else { "off" }))
    })), Some(|cx, t, a| {
        let v = cx.to_string(arg(a, 0))?.to_ascii_lowercase();
        let (vm, h) = host_parts(cx)?;
        let on = match v.as_str() { "on" => true, "off" => false, _ => return Ok(JsValue::UNDEFINED) };
        let doc = h.document_receiver(vm, t)?;
        if !on { h.sub.edit.design_docs.remove(&doc); } else if h.sub.edit.design_docs.insert(doc) {
            if let Some(root) = editable::document_element(&h.page.dom, doc) {
                let (was, p) = (enter_selection(h, doc), Point::new(root, 0));
                select(vm, h, p, p);
                enter_selection(h, was);
            }
        }
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, d, "execCommand", 1, |cx, t, a| {
        let name = cx.to_string(arg(a, 0))?.to_string();
        let value = match arg(a, 2) {
            v if v.is_undefined() => String::new(),
            v if name.eq_ignore_ascii_case("insertHTML") => crate::trusted_types_js::verify_html(cx, v, "Document execCommand")?,
            v => cx.to_string(v)?.to_string(),
        };
        of_document(cx, t, |cx| Ok(JsValue::from_bool(crate::editable_cmd::exec_command(cx, &name, &value)?)))
    });
    method(vm, d, "queryCommandSupported", 1, |cx, _, a| {
        let (name, _) = command(cx, a)?;
        Ok(JsValue::from_bool(crate::editable_cmd::query_supported(&name)))
    });
    method(vm, d, "queryCommandEnabled", 1, |cx, t, a| {
        let (name, _) = command(cx, a)?;
        of_document(cx, t, |cx| with_host(cx, |_, h| Ok(JsValue::from_bool(crate::editable_cmd::query_enabled(h, &name)))))
    });
    method(vm, d, "queryCommandState", 1, |cx, t, a| {
        let (name, _) = command(cx, a)?;
        of_document(cx, t, |cx| with_host(cx, |_, h| Ok(JsValue::from_bool(crate::editable_cmd::query_state(h, &name)))))
    });
    method(vm, d, "queryCommandIndeterm", 1, |_, _, _| Ok(JsValue::FALSE));
    method(vm, d, "queryCommandValue", 1, |cx, t, a| {
        let (name, _) = command(cx, a)?;
        of_document(cx, t, |cx| with_host(cx, |vm, h| { let v = crate::editable_cmd::query_value(h, &name); Ok(vm.new_string(&v)) }))
    });
    let ie = h.bootstrap_root_proto("InputEvent");
    method(vm, ie, "getTargetRanges", 0, |cx, t, _| with_host(cx, |vm, h| {
        let range = match (h.sub.edit.ranges_key, t.as_obj()) {
            (Some(key), Some(obj)) => match vm.get_own(obj, key) {
                Some((makepad_js::object::SlotValue::Data(v), _)) => v,
                _ => JsValue::UNDEFINED,
            },
            _ => JsValue::UNDEFINED,
        };
        let items = if range.is_object() { vec![range] } else { Vec::new() };
        Ok(JsValue::from_obj(vm.new_array(items)))
    }));
}
