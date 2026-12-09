//! The script face of editing: `HTMLElement.prototype.{contentEditable, isContentEditable}`,
//! `Document.prototype.{designMode, execCommand, queryCommandSupported, queryCommandEnabled,
//! queryCommandState, queryCommandValue}`, the directional `Selection` (`anchor*` and `focus*`
//! in the direction it was made, `extend`, `modify`, `deleteFromDocument`) and
//! `InputEvent.prototype.getTargetRanges()`.
use crate::editable::{self, anchor_focus, editing_host, select};
use crate::js_host::{accessor, arg, method, with_host, HostClass, WebHost};
use crate::ranges::{validate, LiveRange, Point};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};

/// A `StaticRange` over `r`.
pub(crate) fn static_range(vm: &mut Vm, h: &mut WebHost, r: LiveRange) -> JsValue {
    let slots = vec![h.wrap_node(vm, r.end.node), JsValue::number(r.end.offset as f64),
        h.wrap_node(vm, r.start.node), JsValue::number(r.start.offset as f64)];
    let proto = h.protos["StaticRange"];
    h.alloc_with_proto(vm, HostClass::StaticRange, proto, 0, slots)
}

fn point_value(vm: &mut Vm, h: &mut WebHost, focus: bool, node: bool) -> JsValue {
    match anchor_focus(h) {
        Some((a, f)) => {
            let p = if focus { f } else { a };
            if node { h.wrap_node(vm, p.node) } else { JsValue::number(p.offset as f64) }
        }
        None if node => JsValue::NULL,
        None => JsValue::number(0.0),
    }
}

/// A command's name and value arguments.
fn command(cx: &mut JsContext, a: &[JsValue]) -> JsResult<(String, String)> {
    let name = cx.to_string(arg(a, 0))?.to_string();
    let value = if arg(a, 2).is_undefined() { String::new() } else { cx.to_string(arg(a, 2))?.to_string() };
    Ok((name, value))
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.sub.edit.ranges_key = Some(vm.atoms.new_private("InputEvent target ranges".into()));
    let he = h.protos["HTMLElement"];
    accessor(vm, he, "contentEditable", Some(|cx, t, _| with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let v = h.page.dom.get_attr(n, "contenteditable").map(str::to_ascii_lowercase);
        let s = match v.as_deref() { Some("" | "true") => "true", Some("false") => "false", Some("plaintext-only") => "plaintext-only", _ => "inherit" };
        Ok(vm.new_string(s))
    })), Some(|cx, t, a| {
        let v = cx.to_string(arg(a, 0))?.to_ascii_lowercase();
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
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
    accessor(vm, he, "isContentEditable", Some(|cx, t, _| with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        Ok(JsValue::from_bool(h.page.dom.is_connected(h.page.doc, n) && editing_host(h, n).is_some()))
    })), None);
    let d = h.protos["Document"];
    accessor(vm, d, "designMode", Some(|cx, _, _| with_host(cx, |vm, h| {
        Ok(vm.new_string(if h.sub.edit.design_mode { "on" } else { "off" }))
    })), Some(|cx, _, a| {
        let v = cx.to_string(arg(a, 0))?.to_ascii_lowercase();
        with_host(cx, |vm, h| {
            let on = match v.as_str() { "on" => true, "off" => false, _ => return Ok(JsValue::UNDEFINED) };
            if on && !h.sub.edit.design_mode {
                if let Some(root) = editable::document_element(&h.page.dom, h.page.doc) {
                    let p = Point::new(root, 0);
                    select(vm, h, p, p);
                }
            }
            h.sub.edit.design_mode = on;
            Ok(JsValue::UNDEFINED)
        })
    }));
    method(vm, d, "execCommand", 1, |cx, _, a| {
        let (name, value) = command(cx, a)?;
        Ok(JsValue::from_bool(crate::editable_cmd::exec_command(cx, &name, &value)?))
    });
    method(vm, d, "queryCommandSupported", 1, |cx, _, a| {
        let (name, _) = command(cx, a)?;
        Ok(JsValue::from_bool(crate::editable_cmd::query_supported(&name)))
    });
    method(vm, d, "queryCommandEnabled", 1, |cx, _, a| {
        let (name, _) = command(cx, a)?;
        with_host(cx, |_, h| Ok(JsValue::from_bool(crate::editable_cmd::query_enabled(h, &name))))
    });
    method(vm, d, "queryCommandState", 1, |cx, _, a| {
        let (name, _) = command(cx, a)?;
        with_host(cx, |_, h| Ok(JsValue::from_bool(crate::editable_cmd::query_state(h, &name))))
    });
    method(vm, d, "queryCommandIndeterm", 1, |_, _, _| Ok(JsValue::FALSE));
    method(vm, d, "queryCommandValue", 1, |cx, _, a| {
        let (name, _) = command(cx, a)?;
        with_host(cx, |vm, h| { let v = crate::editable_cmd::query_value(h, &name); Ok(vm.new_string(&v)) })
    });
    install_selection(vm, h);
    let ie = h.protos["InputEvent"];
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

fn install_selection(vm: &mut Vm, h: &WebHost) {
    let s = h.protos["Selection"];
    accessor(vm, s, "anchorNode", Some(|cx, _, _| with_host(cx, |vm, h| Ok(point_value(vm, h, false, true)))), None);
    accessor(vm, s, "anchorOffset", Some(|cx, _, _| with_host(cx, |vm, h| Ok(point_value(vm, h, false, false)))), None);
    accessor(vm, s, "focusNode", Some(|cx, _, _| with_host(cx, |vm, h| Ok(point_value(vm, h, true, true)))), None);
    accessor(vm, s, "focusOffset", Some(|cx, _, _| with_host(cx, |vm, h| Ok(point_value(vm, h, true, false)))), None);
    method(vm, s, "extend", 1, |cx, _, a| {
        let offset = if a.len() > 1 { cx.to_uint32(a[1])? as usize } else { 0 };
        with_host(cx, |vm, h| {
            let n = h.node(vm, arg(a, 0), HostClass::Node)?;
            let Some((anchor, _)) = anchor_focus(h) else {
                return Err(h.dom_exception(vm, "InvalidStateError", "There is no selection to extend"));
            };
            let p = Point::new(n, offset);
            validate(vm, h, p)?;
            select(vm, h, anchor, p);
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, s, "modify", 3, |cx, _, a| {
        let alter = cx.to_string(arg(a, 0))?.to_ascii_lowercase();
        let dir = cx.to_string(arg(a, 1))?.to_ascii_lowercase();
        let unit = cx.to_string(arg(a, 2))?.to_ascii_lowercase();
        let forward = matches!(dir.as_str(), "forward" | "right");
        let key = match unit.as_str() {
            "lineboundary" | "paragraphboundary" => if forward { "End" } else { "Home" },
            "line" | "paragraph" => if forward { "ArrowDown" } else { "ArrowUp" },
            _ => if forward { "ArrowRight" } else { "ArrowLeft" },
        };
        let host = with_host(cx, |_, h| {
            let dom = &h.page.dom;
            let body = dom.descendants(h.page.doc).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("body")));
            Ok(anchor_focus(h).and_then(|(_, f)| editing_host(h, f.node).map(|(n, _)| n).or(body)))
        })?;
        if let Some(host) = host { crate::editable_cmd::navigate(cx, host, key, alter == "extend", unit == "word")?; }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, s, "deleteFromDocument", 0, |cx, _, _| {
        let target = with_host(cx, |vm, h| {
            let Some((a, f)) = anchor_focus(h).filter(|(a, f)| a != f) else { return Ok(None) };
            if let Some((host, mode)) = editing_host(h, a.node).filter(|(x, _)| h.page.dom.contains(*x, f.node)) {
                return Ok(Some((host, mode)));
            }
            let root = crate::ranges::common(&h.page.dom, a.node, f.node);
            let p = editable::delete_range(h, root, a, f)?;
            select(vm, h, p, p);
            Ok(None)
        })?;
        match target {
            Some((host, mode)) => { editable::run_op(cx, host, mode, editable::EditOp::DeleteSelection, None)?; }
            None => { crate::custom_elements_js::mutated(cx, JsValue::UNDEFINED)?; }
        }
        Ok(JsValue::UNDEFINED)
    });
}
