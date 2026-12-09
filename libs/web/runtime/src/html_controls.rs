#![forbid(unsafe_code)]
//! HTMLTableElement / HTMLTableSectionElement / HTMLTableRowElement,
//! HTMLFormElement / control constraint validation (`checkValidity`, `validity`),
//! HTMLScriptElement `crossOrigin` / `referrerPolicy`, `HTMLFrameElement`,
//! and `window.stop()`.
use crate::collections_js::{eval_collection, wrap_collection, LiveCollection, LiveCollectionKind};
use crate::custom_elements_js::{mutated, set_attr as ce_attr};
use crate::dom_adapter::{is_checked, is_disabled};
use crate::form_build::input_type;
use crate::interaction::form_owner;
use crate::js_host::{accessor, arg, field, method, with_host, HostAction, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_dom::{Dom, Namespace, NodeId};

const REFERRER_POLICIES: &[&str] = &[
    "no-referrer",
    "no-referrer-when-downgrade",
    "same-origin",
    "origin",
    "strict-origin",
    "origin-when-cross-origin",
    "strict-origin-when-cross-origin",
    "unsafe-url",
];

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    // HTMLScriptElement: crossOrigin, referrerPolicy & charset
    let script = h.protos["HTMLScriptElement"];
    accessor(
        vm,
        script,
        "charset",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                Ok(vm.new_string(h.page.dom.get_attr(n, "charset").unwrap_or("")))
            })
        }),
        Some(|cx, t, a| {
            let s = cx.to_string(arg(a, 0))?.to_string();
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                ce_attr(h, n, "charset", Some(&s));
                Ok(JsValue::UNDEFINED)
            })
        }),
    );
    let html_el = h.protos["HTMLElement"];
    accessor(
        vm,
        html_el,
        "popover",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                let Some(raw) = h.page.dom.get_attr(n, "popover") else { return Ok(JsValue::NULL) };
                let out = if raw.eq_ignore_ascii_case("manual") { "manual" } else { "auto" };
                Ok(vm.new_string(out))
            })
        }),
        Some(|cx, t, a| {
            let v = arg(a, 0);
            let s = if v.is_null() { None } else { Some(cx.to_string(v)?.to_string()) };
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                ce_attr(h, n, "popover", s.as_deref());
                if s.is_none() { h.media.open_popovers.remove(&n); }
                Ok(JsValue::UNDEFINED)
            })
        }),
    );
    method(vm, html_el, "showPopover", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            if !h.page.dom.has_attr(n, "popover") {
                return Err(h.dom_exception(vm, "NotSupportedError", "Element is not a popover"));
            }
            if !h.is_in_active_doc(n) {
                return Err(h.dom_exception(vm, "InvalidStateError", "Disconnected popover"));
            }
            h.media.open_popovers.insert(n);
            h.dirty.style = true;
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, html_el, "hidePopover", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            if !h.page.dom.has_attr(n, "popover") {
                return Err(h.dom_exception(vm, "NotSupportedError", "Element is not a popover"));
            }
            h.media.open_popovers.remove(&n);
            h.dirty.style = true;
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, html_el, "togglePopover", 0, |cx, t, a| {
        let force = a.first().filter(|v| !v.is_undefined()).map(|&v| cx.vm.truthy(v));
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            if !h.page.dom.has_attr(n, "popover") {
                return Err(h.dom_exception(vm, "NotSupportedError", "Element is not a popover"));
            }
            let open = force.unwrap_or(!h.media.open_popovers.contains(&n));
            if open {
                if !h.is_in_active_doc(n) {
                    return Err(h.dom_exception(vm, "InvalidStateError", "Disconnected popover"));
                }
                h.media.open_popovers.insert(n);
            } else {
                h.media.open_popovers.remove(&n);
            }
            h.dirty.style = true;
            Ok(JsValue::from_bool(open))
        })
    });
    accessor(
        vm,
        script,
        "crossOrigin",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                let Some(val) = h.page.dom.get_attr(n, "crossorigin") else {
                    return Ok(JsValue::NULL);
                };
                if val.eq_ignore_ascii_case("use-credentials") {
                    Ok(vm.new_string("use-credentials"))
                } else {
                    Ok(vm.new_string("anonymous"))
                }
            })
        }),
        Some(|cx, t, a| {
            let v = arg(a, 0);
            let s = if v.is_null() { None } else { Some(cx.to_string(v)?.to_string()) };
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                ce_attr(h, n, "crossorigin", s.as_deref());
                Ok(JsValue::UNDEFINED)
            })
        }),
    );
    accessor(
        vm,
        script,
        "referrerPolicy",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                let raw = h.page.dom.get_attr(n, "referrerpolicy").unwrap_or("");
                let lower = raw.to_ascii_lowercase();
                if REFERRER_POLICIES.contains(&lower.as_str()) {
                    Ok(vm.new_string(&lower))
                } else {
                    Ok(vm.new_string(""))
                }
            })
        }),
        Some(|cx, t, a| {
            let s = cx.to_string(arg(a, 0))?.to_string();
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                ce_attr(h, n, "referrerpolicy", Some(&s));
                Ok(JsValue::UNDEFINED)
            })
        }),
    );

    // HTMLFrameElement: contentWindow & contentDocument
    let frame = h.protos["HTMLFrameElement"];
    accessor(vm, frame, "contentWindow", Some(crate::frames::get_content_window_pub), None);
    accessor(vm, frame, "contentDocument", Some(crate::frames::get_content_document_pub), None);

    // HTMLTableElement
    let table = h.protos["HTMLTableElement"];
    accessor(vm, table, "tBodies", Some(|cx, t, _| table_col(cx, t, LiveCollectionKind::TableBodies)), None);
    accessor(vm, table, "rows", Some(|cx, t, _| table_col(cx, t, LiveCollectionKind::TableRows)), None);
    accessor(vm, table, "caption", Some(|cx, t, _| table_first(cx, t, "caption")), None);
    accessor(vm, table, "tHead", Some(|cx, t, _| table_first(cx, t, "thead")), None);
    accessor(vm, table, "tFoot", Some(|cx, t, _| table_first(cx, t, "tfoot")), None);
    method(vm, table, "deleteRow", 1, |cx, t, a| delete_row(cx, t, a, true));
    method(vm, table, "insertRow", 0, |cx, t, a| insert_row(cx, t, a, true));

    // HTMLTableSectionElement (tbody, thead, tfoot)
    let section = h.protos["HTMLTableSectionElement"];
    accessor(vm, section, "rows", Some(|cx, t, _| table_col(cx, t, LiveCollectionKind::SectionRows)), None);
    method(vm, section, "deleteRow", 1, |cx, t, a| delete_row(cx, t, a, false));
    method(vm, section, "insertRow", 0, |cx, t, a| insert_row(cx, t, a, false));

    // HTMLTableRowElement (tr)
    let row = h.protos["HTMLTableRowElement"];
    accessor(vm, row, "cells", Some(|cx, t, _| table_col(cx, t, LiveCollectionKind::RowCells)), None);
    method(vm, row, "deleteCell", 1, delete_cell);
    method(vm, row, "insertCell", 0, insert_cell);

    // HTMLFormElement & form control constraint validation
    let form = h.protos["HTMLFormElement"];
    method(vm, form, "checkValidity", 0, form_check_validity);
    method(vm, form, "reportValidity", 0, form_check_validity);

    for iface in ["HTMLInputElement", "HTMLSelectElement", "HTMLTextAreaElement", "HTMLButtonElement"] {
        let p = h.protos[iface];
        accessor(vm, p, "validity", Some(control_validity), None);
        method(vm, p, "checkValidity", 0, control_check_validity);
        method(vm, p, "reportValidity", 0, control_check_validity);
    }
    for iface in ["HTMLInputElement", "HTMLSelectElement", "HTMLTextAreaElement"] {
        let p = h.protos[iface];
        accessor(
            vm,
            p,
            "required",
            Some(|cx, t, _| {
                with_host(cx, |vm, h| {
                    let n = h.node(vm, t, HostClass::Node)?;
                    Ok(JsValue::from_bool(h.page.dom.has_attr(n, "required")))
                })
            }),
            Some(|cx, t, a| {
                let on = cx.vm.truthy(arg(a, 0));
                with_host(cx, |vm, h| {
                    let n = h.node(vm, t, HostClass::Node)?;
                    ce_attr(h, n, "required", on.then_some(""));
                    Ok(JsValue::UNDEFINED)
                })
            }),
        );
    }

    // window.stop()
    method(vm, h.protos["Window"], "stop", 0, |cx, _, _| {
        with_host(cx, |_, h| {
            h.actions.push(HostAction::WindowStop);
            Ok(JsValue::UNDEFINED)
        })
    });

    // HTMLElement.inert reflected boolean attribute
    accessor(
        vm,
        h.protos["HTMLElement"],
        "inert",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                Ok(JsValue::from_bool(h.page.dom.has_attr(n, "inert")))
            })
        }),
        Some(|cx, t, a| {
            let on = cx.vm.truthy(arg(a, 0));
            let res = with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                ce_attr(h, n, "inert", on.then_some(""));
                Ok(JsValue::UNDEFINED)
            })?;
            mutated(cx, res)
        }),
    );

    // HTMLSelectElement.length
    accessor(
        vm,
        h.protos["HTMLSelectElement"],
        "length",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                let opts = eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::Options });
                Ok(JsValue::number(opts.len() as f64))
            })
        }),
        None,
    );

    // HTMLInputElement & HTMLTextAreaElement text selection API
    for iface in ["HTMLInputElement", "HTMLTextAreaElement"] {
        let p = h.protos[iface];
        accessor(
            vm,
            p,
            "selectionStart",
            Some(|cx, t, _| text_sel_get(cx, t, 0)),
            Some(|cx, t, a| text_sel_set(cx, t, arg(a, 0), 0)),
        );
        accessor(
            vm,
            p,
            "selectionEnd",
            Some(|cx, t, _| text_sel_get(cx, t, 1)),
            Some(|cx, t, a| text_sel_set(cx, t, arg(a, 0), 1)),
        );
        accessor(
            vm,
            p,
            "selectionDirection",
            Some(|cx, t, _| text_sel_get(cx, t, 2)),
            Some(|cx, t, a| text_sel_set(cx, t, arg(a, 0), 2)),
        );
        method(vm, p, "setSelectionRange", 2, set_selection_range);
    }

    // HTMLHyperlinkElementUtils (HTMLAnchorElement / HTMLAreaElement) URL decomposition
    for iface in ["HTMLAnchorElement", "HTMLAreaElement"] {
        let p = h.protos[iface];
        accessor(vm, p, "origin", Some(|cx, t, _| anchor_url_get(cx, t, "origin")), None);
        macro_rules! url_part {
            ($($k:literal),+) => { $(accessor(vm, p, $k,
                Some(|cx, t, _| anchor_url_get(cx, t, $k)),
                Some(|cx, t, a| anchor_url_set(cx, t, $k, arg(a, 0))));)+ };
        }
        url_part!("protocol", "host", "hostname", "port", "pathname", "search", "hash");
    }
}

fn anchor_parsed_url(h: &WebHost, n: NodeId) -> Option<makepad_web_net::Url> {
    let raw = h.page.dom.get_attr(n, "href")?;
    let base = h.document_base(h.owner_document(n));
    makepad_web_net::Url::parse_with_base(raw, &base).ok()
}

fn anchor_url_get(cx: &mut JsContext, t: JsValue, part: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let Some(u) = anchor_parsed_url(h, n) else { return Ok(vm.new_string("")) };
        Ok(vm.new_string(&crate::web_apis::component(&u, part)))
    })
}

fn anchor_url_set(cx: &mut JsContext, t: JsValue, part: &str, v: JsValue) -> JsResult<JsValue> {
    let val = cx.to_string(v)?.to_string();
    let res = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let Some(u) = anchor_parsed_url(h, n) else { return Ok(JsValue::UNDEFINED) };
        if let Some(next) = crate::web_apis::rebuild_url(&u, part, &val) {
            let s = next.to_string();
            ce_attr(h, n, "href", Some(&s));
        }
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, res)
}

fn table_col(cx: &mut JsContext, t: JsValue, kind: LiveCollectionKind) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if let Some(slot) = kind.cache_slot() {
            if let Some(&obj) = h.cached_collections.get(&(n, slot)) {
                return Ok(JsValue::from_obj(obj));
            }
            let v = wrap_collection(vm, h, LiveCollection { root: n, kind });
            if let Some(obj) = v.as_obj() {
                h.cached_collections.insert((n, slot), obj);
            }
            return Ok(v);
        }
        Ok(wrap_collection(vm, h, LiveCollection { root: n, kind }))
    })
}

fn table_first(cx: &mut JsContext, t: JsValue, tag: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let found = h.page.dom.children(n).find(|&c| h.page.dom.element_data(c).is_some_and(|e| e.is_html(tag)));
        Ok(found.map_or(JsValue::NULL, |c| h.wrap_node(vm, c)))
    })
}

fn delete_row(cx: &mut JsContext, t: JsValue, a: &[JsValue], is_table: bool) -> JsResult<JsValue> {
    let idx = cx.to_int32(arg(a, 0))?;
    let res = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let kind = if is_table { LiveCollectionKind::TableRows } else { LiveCollectionKind::SectionRows };
        let rows = eval_collection(h, &LiveCollection { root: n, kind });
        let target = if idx == -1 {
            rows.last().copied()
        } else if idx >= 0 {
            rows.get(idx as usize).copied()
        } else {
            None
        };
        let Some(row) = target else {
            return Err(h.dom_exception(vm, "IndexSizeError", "Row index out of range"));
        };
        crate::dom_bindings::detach(h, row);
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, res)
}

fn insert_row(cx: &mut JsContext, t: JsValue, a: &[JsValue], is_table: bool) -> JsResult<JsValue> {
    let idx = if a.is_empty() || a[0].is_undefined() { -1 } else { cx.to_int32(a[0])? };
    let res = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let kind = if is_table { LiveCollectionKind::TableRows } else { LiveCollectionKind::SectionRows };
        let rows = eval_collection(h, &LiveCollection { root: n, kind });
        if idx < -1 || (idx >= 0 && (idx as usize) > rows.len()) {
            return Err(h.dom_exception(vm, "IndexSizeError", "Row index out of range"));
        }
        let tr = h.page.dom.create_element(Namespace::Html, "tr");
        let owner = h.owner_document(n);
        h.set_owner(tr, owner);
        let (parent, before) = if !is_table {
            let before = if idx == -1 || (idx as usize) == rows.len() { None } else { Some(rows[idx as usize]) };
            (n, before)
        } else if rows.is_empty() {
            let tbody = h.page.dom.children(n)
                .filter(|&c| h.page.dom.element_data(c).is_some_and(|e| e.is_html("tbody")))
                .last()
                .unwrap_or_else(|| {
                    let tb = h.page.dom.create_element(Namespace::Html, "tbody");
                    h.set_owner(tb, owner);
                    let _ = h.page.dom.append_child(n, tb);
                    tb
                });
            (tbody, None)
        } else if idx == -1 || (idx as usize) == rows.len() {
            let last_parent = h.page.dom.parent(*rows.last().unwrap()).unwrap_or(n);
            (last_parent, None)
        } else {
            let ref_row = rows[idx as usize];
            let p = h.page.dom.parent(ref_row).unwrap_or(n);
            (p, Some(ref_row))
        };
        let _ = h.page.dom.insert_before(parent, tr, before);
        h.dirty.hints = true;
        Ok(h.wrap_node(vm, tr))
    })?;
    mutated(cx, res)
}

fn delete_cell(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_int32(arg(a, 0))?;
    let res = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let cells = eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::RowCells });
        let target = if idx == -1 { cells.last().copied() } else if idx >= 0 { cells.get(idx as usize).copied() } else { None };
        let Some(cell) = target else {
            return Err(h.dom_exception(vm, "IndexSizeError", "Cell index out of range"));
        };
        crate::dom_bindings::detach(h, cell);
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, res)
}

fn insert_cell(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let idx = if a.is_empty() || a[0].is_undefined() { -1 } else { cx.to_int32(a[0])? };
    let res = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let cells = eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::RowCells });
        if idx < -1 || (idx >= 0 && (idx as usize) > cells.len()) {
            return Err(h.dom_exception(vm, "IndexSizeError", "Cell index out of range"));
        }
        let td = h.page.dom.create_element(Namespace::Html, "td");
        let owner = h.owner_document(n);
        h.set_owner(td, owner);
        let before = if idx == -1 || (idx as usize) == cells.len() { None } else { Some(cells[idx as usize]) };
        let _ = h.page.dom.insert_before(n, td, before);
        h.dirty.hints = true;
        Ok(h.wrap_node(vm, td))
    })?;
    mutated(cx, res)
}

pub(crate) fn value_missing(dom: &Dom, h: &WebHost, n: NodeId) -> bool {
    let Some(e) = dom.element_data(n) else { return false };
    if is_disabled(dom, n) || e.attr("readonly").is_some() { return false; }
    if e.is_html("input") {
        let kind = input_type(e);
        if matches!(kind.as_str(), "hidden" | "button" | "submit" | "reset" | "image" | "range" | "color") {
            return false;
        }
        if kind == "checkbox" {
            return e.attr("required").is_some() && !is_checked(e);
        }
        if kind == "radio" {
            let doc = h.owner_document(n);
            let owner = form_owner(dom, doc, n);
            let name = e.attr("name").unwrap_or("");
            if name.is_empty() {
                return e.attr("required").is_some() && !is_checked(e);
            }
            let root = dom.subtree_root(n);
            let mut any_required = false;
            let mut any_checked = false;
            for c in dom.descendants(root) {
                let Some(ce) = dom.element_data(c) else { continue };
                if ce.is_html("input")
                    && input_type(ce) == "radio"
                    && ce.attr("name") == Some(name)
                    && form_owner(dom, doc, c) == owner
                {
                    if ce.attr("required").is_some() { any_required = true; }
                    if is_checked(ce) { any_checked = true; }
                }
            }
            return any_required && !any_checked;
        }
        if e.attr("required").is_none() { return false; }
        let val = e.form.as_ref().and_then(|f| f.value.as_deref()).or_else(|| e.attr("value")).unwrap_or("");
        return val.is_empty();
    }
    if e.is_html("textarea") {
        if e.attr("required").is_none() { return false; }
        let val = e.form.as_ref().and_then(|f| f.value.clone()).unwrap_or_else(|| dom.text_content(n));
        return val.is_empty();
    }
    if e.is_html("select") {
        if e.attr("required").is_none() { return false; }
        let opts = eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::Options });
        let selected = opts.iter().copied().find(|&o| {
            h.attrs.option_selected.get(&o).copied().unwrap_or_else(|| dom.has_attr(o, "selected"))
        }).or_else(|| opts.first().copied());
        let val = selected.map(|o| dom.get_attr(o, "value").map(str::to_owned).unwrap_or_else(|| dom.text_content(o))).unwrap_or_default();
        return val.is_empty();
    }
    false
}

fn control_validity(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let missing = value_missing(&h.page.dom, h, n);
        let obj = vm.new_object();
        field(vm, obj, "valueMissing", JsValue::from_bool(missing));
        for k in ["typeMismatch", "patternMismatch", "tooLong", "tooShort", "rangeUnderflow", "rangeOverflow", "stepMismatch", "badInput", "customError"] {
            field(vm, obj, k, JsValue::FALSE);
        }
        field(vm, obj, "valid", JsValue::from_bool(!missing));
        Ok(JsValue::from_obj(obj))
    })
}

fn control_check_validity(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let valid = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        Ok(!value_missing(&h.page.dom, h, n))
    })?;
    Ok(JsValue::from_bool(valid))
}

fn form_check_validity(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let valid = with_host(cx, |vm, h| {
        let form = h.node(vm, t, HostClass::Node)?;
        let controls = eval_collection(h, &LiveCollection { root: form, kind: LiveCollectionKind::Elements });
        Ok(!controls.into_iter().any(|c| value_missing(&h.page.dom, h, c)))
    })?;
    Ok(JsValue::from_bool(valid))
}

/// Evaluates HTML table collections (`tBodies`, `table.rows`, `section.rows`, `tr.cells`).
pub(crate) fn eval_table_collection(dom: &Dom, root: NodeId, kind: &LiveCollectionKind) -> Vec<NodeId> {
    match kind {
        LiveCollectionKind::TableBodies => dom.children(root)
            .filter(|&c| dom.element_data(c).is_some_and(|e| e.is_html("tbody")))
            .collect(),
        LiveCollectionKind::TableRows => {
            let mut out = Vec::new();
            let push_rows = |sec: NodeId, out: &mut Vec<NodeId>| {
                for r in dom.children(sec) {
                    if dom.element_data(r).is_some_and(|e| e.is_html("tr")) { out.push(r); }
                }
            };
            for c in dom.children(root) {
                if dom.element_data(c).is_some_and(|e| e.is_html("thead")) { push_rows(c, &mut out); }
            }
            for c in dom.children(root) {
                if let Some(e) = dom.element_data(c) {
                    if e.is_html("tr") { out.push(c); }
                    else if e.is_html("tbody") { push_rows(c, &mut out); }
                }
            }
            for c in dom.children(root) {
                if dom.element_data(c).is_some_and(|e| e.is_html("tfoot")) { push_rows(c, &mut out); }
            }
            out
        }
        LiveCollectionKind::SectionRows => dom.children(root)
            .filter(|&c| dom.element_data(c).is_some_and(|e| e.is_html("tr")))
            .collect(),
        LiveCollectionKind::RowCells => dom.children(root)
            .filter(|&c| dom.element_data(c).is_some_and(|e| e.is_html("td") || e.is_html("th")))
            .collect(),
        _ => Vec::new(),
    }
}

fn supports_text_selection(dom: &Dom, n: NodeId) -> bool {
    dom.element_data(n).is_some_and(|e| {
        e.is_html("textarea")
            || (e.is_html("input")
                && matches!(input_type(e).as_str(), "text" | "search" | "url" | "tel" | "password"))
    })
}

fn text_sel_len(dom: &Dom, n: NodeId) -> usize {
    crate::tree_build::control_value(dom, n).encode_utf16().count()
}

fn text_sel_get(cx: &mut JsContext, t: JsValue, slot: u8) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !supports_text_selection(&h.page.dom, n) {
            return Ok(JsValue::NULL);
        }
        let len = text_sel_len(&h.page.dom, n);
        let (start, end, dir) = h
            .attrs
            .text_selection
            .get(&n)
            .copied()
            .unwrap_or((0, 0, "none"));
        let (start, end) = (start.min(len), end.min(len));
        Ok(match slot {
            0 => JsValue::number(start as f64),
            1 => JsValue::number(end as f64),
            _ => vm.new_string(dir),
        })
    })
}

fn text_sel_set(cx: &mut JsContext, t: JsValue, v: JsValue, slot: u8) -> JsResult<JsValue> {
    let dir_str = if slot == 2 { Some(cx.to_string(v)?.to_string()) } else { None };
    let num_val = if slot != 2 {
        if v.is_nullish() { 0 } else { cx.to_uint32(v)? as usize }
    } else {
        0
    };
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !supports_text_selection(&h.page.dom, n) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Element does not support selection"));
        }
        let len = text_sel_len(&h.page.dom, n);
        let (mut start, mut end, mut dir) = h
            .attrs
            .text_selection
            .get(&n)
            .copied()
            .unwrap_or((0, 0, "none"));
        match slot {
            0 => {
                start = num_val.min(len);
                if start > end { end = start; }
            }
            1 => {
                end = num_val.min(len);
                if end < start { start = end; }
            }
            _ => {
                dir = match dir_str.as_deref() {
                    Some("forward") => "forward",
                    Some("backward") => "backward",
                    _ => "none",
                };
            }
        }
        h.attrs.text_selection.insert(n, (start, end, dir));
        caret_to_selection(h, n, start, end, dir);
        Ok(JsValue::UNDEFINED)
    })
}

/// Moves the caret of `n`, when it has focus, to the focus end of its new selection (its start
/// when backward): the selection is in UTF-16 units, the caret in chars.
fn caret_to_selection(h: &mut WebHost, n: NodeId, start: usize, end: usize, dir: &str) {
    if h.input.focus != Some(n) {
        return;
    }
    let value = crate::tree_build::control_value(&h.page.dom, n);
    let at = if dir == "backward" { start } else { end };
    h.input.caret = value[..crate::editable::byte_at16(&value, at)].chars().count();
    // A focused `<textarea>` lays its caret out with its text.
    if h.page.dom.element_data(n).is_some_and(|e| e.is_html("textarea")) {
        h.dirty.layout = true;
    }
}

fn set_selection_range(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.len() < 2 {
        return Err(cx.vm.type_error("setSelectionRange requires 2 arguments"));
    }
    let start = cx.to_uint32(a[0])? as usize;
    let end = cx.to_uint32(a[1])? as usize;
    let dir_s = if arg(a, 2).is_undefined() {
        None
    } else {
        Some(cx.to_string(a[2])?.to_string())
    };
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !supports_text_selection(&h.page.dom, n) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Element does not support selection"));
        }
        let len = text_sel_len(&h.page.dom, n);
        let end = end.min(len);
        let start = start.min(end);
        let dir = match dir_s.as_deref() {
            Some("forward") => "forward",
            Some("backward") => "backward",
            _ => "none",
        };
        h.attrs.text_selection.insert(n, (start, end, dir));
        caret_to_selection(h, n, start, end, dir);
        Ok(JsValue::UNDEFINED)
    })
}

fn enclosing_select(dom: &Dom, node: NodeId) -> Option<NodeId> {
    let mut cur = Some(node);
    while let Some(n) = cur {
        if dom.element_data(n).is_some_and(|e| e.is_html("select")) {
            return Some(n);
        }
        cur = dom.parent(n);
    }
    None
}

fn is_single_select(dom: &Dom, select: NodeId) -> bool {
    let Some(e) = dom.element_data(select) else { return false };
    if !e.is_html("select") || e.attr("multiple").is_some() {
        return false;
    }
    e.attr("size")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_none_or(|sz| sz <= 1)
}

fn ensure_select_reset(h: &mut WebHost, select: NodeId, preferred: Option<NodeId>) {
    if !is_single_select(&h.page.dom, select) {
        return;
    }
    let opts = eval_collection(h, &LiveCollection { root: select, kind: LiveCollectionKind::Options });
    for &opt in &opts {
        let init = h.page.dom.has_attr(opt, "selected");
        h.attrs.option_selected.entry(opt).or_insert(init);
    }
    if let Some(pref) = preferred.filter(|p| opts.contains(p) && h.attrs.option_selected.get(p).copied().unwrap_or(false)) {
        for &opt in &opts {
            h.attrs.option_selected.insert(opt, opt == pref);
        }
        return;
    }
    let selected: Vec<NodeId> = opts
        .iter()
        .copied()
        .filter(|o| h.attrs.option_selected.get(o).copied().unwrap_or(false))
        .collect();
    if selected.is_empty() {
        if let Some(&first_enabled) = opts.iter().find(|&&o| !is_disabled(&h.page.dom, o)) {
            h.attrs.option_selected.insert(first_enabled, true);
        }
    } else if selected.len() > 1 {
        let winner = *selected.last().unwrap();
        for &opt in &opts {
            h.attrs.option_selected.insert(opt, opt == winner);
        }
    }
}

pub(crate) fn option_is_selected(h: &mut WebHost, opt: NodeId) -> bool {
    if let Some(select) = enclosing_select(&h.page.dom, opt) {
        let opts = eval_collection(h, &LiveCollection { root: select, kind: LiveCollectionKind::Options });
        if !opts.iter().any(|o| h.attrs.option_selected.contains_key(o)) {
            ensure_select_reset(h, select, None);
        }
    }
    h.attrs
        .option_selected
        .get(&opt)
        .copied()
        .unwrap_or_else(|| h.page.dom.has_attr(opt, "selected"))
}

pub(crate) fn set_option_selected(h: &mut WebHost, opt: NodeId, on: bool) {
    h.attrs.option_selected.insert(opt, on);
    if on {
        if let Some(select) = enclosing_select(&h.page.dom, opt) {
            if is_single_select(&h.page.dom, select) {
                let opts = eval_collection(h, &LiveCollection { root: select, kind: LiveCollectionKind::Options });
                for o in opts {
                    h.attrs.option_selected.insert(o, o == opt);
                }
            }
        }
    }
    h.dirty.style = true;
}

pub(crate) fn sync_select_before_move(h: &mut WebHost, old_parent: Option<NodeId>, node: NodeId) {
    if let Some(op) = old_parent {
        if let Some(select) = enclosing_select(&h.page.dom, op) {
            ensure_select_reset(h, select, None);
        }
    }
    let _ = node;
}

pub(crate) fn sync_select_after_change(h: &mut WebHost, old_parent: Option<NodeId>, new_parent: NodeId, moved: NodeId) {
    if let Some(op) = old_parent {
        if let Some(old_select) = enclosing_select(&h.page.dom, op) {
            ensure_select_reset(h, old_select, None);
        }
    }
    if let Some(new_select) = enclosing_select(&h.page.dom, new_parent) {
        let preferred = if h.page.dom.element_data(moved).is_some_and(|e| e.is_html("option")) {
            Some(moved)
        } else {
            h.page
                .dom
                .descendants(moved)
                .filter(|&n| h.page.dom.element_data(n).is_some_and(|e| e.is_html("option")))
                .filter(|&o| h.attrs.option_selected.get(&o).copied().unwrap_or_else(|| h.page.dom.has_attr(o, "selected")))
                .last()
        };
        ensure_select_reset(h, new_select, preferred);
    }
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeConfig};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};

    fn caret_after(p: &mut PageSession, source: &str) -> usize {
        p.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        p.host.input.caret
    }

    #[test]
    fn selection_setters_move_only_the_focused_caret_in_chars() {
        let mut p = PageSession::new(Size::new(200., 100.), RuntimeConfig::default());
        let html = "<textarea id=t>\u{1F600}ab</textarea><input id=u value=xyz>";
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let find = "window.t = document.getElementById('t'); window.u = document.getElementById('u');";
        assert_eq!(caret_after(&mut p, &format!("{find} t.focus(); t.setSelectionRange(2, 2)")), 1,
            "UTF-16 offset 2 stands after the emoji, one char in");
        assert_eq!(caret_after(&mut p, "t.setSelectionRange(2, 4, 'backward')"), 1, "a backward selection's caret is at its start");
        assert_eq!(caret_after(&mut p, "t.setSelectionRange(0, 4)"), 3, "a forward selection's caret is at its end");
        assert_eq!(caret_after(&mut p, "u.setSelectionRange(1, 1)"), 3, "an unfocused control's selection leaves the caret alone");
        assert_eq!(caret_after(&mut p, "t.selectionEnd = 2"), 1, "the selectionEnd setter moves the focused caret too");
        assert_eq!(caret_after(&mut p, "u.selectionStart = 0"), 1, "and leaves it alone for an unfocused control");
    }
}
