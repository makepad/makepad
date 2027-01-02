#![forbid(unsafe_code)]
//! HTMLTableElement / HTMLTableSectionElement / HTMLTableRowElement,
//! HTMLFormElement / control constraint validation (`checkValidity`, `validity`),
//! HTMLScriptElement `crossOrigin` / `referrerPolicy`, `HTMLFrameElement`,
//! and `window.stop()`.
use crate::collections_js::{eval_collection, wrap_collection, LiveCollection, LiveCollectionKind};
use crate::custom_elements_js::{mutated, set_attr as ce_attr};
use crate::dom_adapter::{is_checked, is_disabled};
use crate::form_build::{control_value, input_type_name, number_to_value, sanitize, value_to_number, StepRange};
use crate::interaction::form_owner;
use crate::js_host::{accessor, arg, field, method, prop, node_receiver, node_parts, with_dom_node, host_parts, with_host, HostAction, HostClass, WebHost};
use makepad_compact_str::CompactStr;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, PropFlags};
use makepad_web_dom::{Dom, Namespace, NodeId};
use std::rc::Rc;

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

/// Bind each Web IDL name and its content attribute or field to the same pair of
/// callbacks. The keys are constants, so no closure environment is needed.
macro_rules! reflected_attrs {
    ($vm:expr, $proto:expr, $get:path, $set:path; $($name:literal => $key:expr),+ $(,)?) => {{
        let proto = $proto;
        $($crate::js_host::accessor($vm, proto, $name,
            Some(|cx, t, _| $get(cx, t, $key)),
            Some(|cx, t, a| $set(cx, t, $key, $crate::js_host::arg(a, 0))));)+
    }};
}
pub(crate) use reflected_attrs;

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    install_reflections(vm, h);
    let html_el = h.bootstrap_root_proto("HTMLElement");
    accessor(
        vm,
        html_el,
        "popover",
        Some(|cx, t, _| {
            let (vm, h, n) = node_parts(cx, t)?;
            let Some(raw) = h.page.dom.get_attr(n, "popover") else { return Ok(JsValue::NULL) };
            let out = match raw.to_ascii_lowercase().as_str() {
                "" | "auto" => "auto",
                "hint" => "hint",
                _ => "manual",
            };
            Ok(vm.new_string(out))
        }),
        Some(|cx, t, a| {
            let v = arg(a, 0);
            let s = if v.is_null() { None } else { Some(cx.to_string(v)?) };
            let (_, h, n) = node_parts(cx, t)?;
            ce_attr(h, n, "popover", s.as_deref());
            if s.is_none() { h.media.open_popovers.remove(&n); }
            Ok(JsValue::UNDEFINED)
        }),
    );
    method(vm, html_el, "showPopover", 0, |cx, t, _| set_popover(cx, t, Some(true)));
    method(vm, html_el, "hidePopover", 0, |cx, t, _| set_popover(cx, t, Some(false)));
    method(vm, html_el, "togglePopover", 0, |cx, t, a| {
        let force = a.first().filter(|v| !v.is_undefined() && !v.is_object()).map(|&v| cx.vm.truthy(v));
        set_popover(cx, t, force)
    });
    for iface in ["HTMLButtonElement", "HTMLInputElement"] {
        let p = h.bootstrap_root_proto(iface);
        accessor(vm, p, "popoverTargetAction",
            Some(|cx, t, _| get_keyword(cx, t, "popovertargetaction", &["toggle", "show", "hide"], "toggle", "toggle")),
            Some(|cx, t, a| set_string(cx, t, "popovertargetaction", arg(a, 0))));
        accessor(vm, p, "popoverTargetElement", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
            let dom = &h.page.dom;
            let target = dom.get_attr(n, "popovertarget").and_then(|id| element_by_id(dom, n, id));
            Ok(target.map_or(JsValue::NULL, |target| h.wrap_node(vm, target)))
        })), None);
    }

    install_validation(vm, h);
    install_controls(vm, h);
    install_tables(vm, h);

    // window.stop()
    method(vm, vm.global, "stop", 0, |cx, t, _| {
        let window = crate::window_attributes::receiver(cx, t, true)?;
        let (_, h) = host_parts(cx)?;
        let frame = h.frames.by_window.get(&window).copied();
        // A later open in this same script must already see the abort.
        let (doc, parsing) = match frame.and_then(|id| h.frames.by_iframe.get(&id)) {
            Some(f) => (f.doc, f.parser.is_some()),
            None => (h.page.doc, h.page.parser.is_some()),
        };
        if h.documents.open_parsers.remove(&doc).is_some() || parsing {
            h.documents.stopped_parsers.insert(doc, crate::documents::ParserStop::Aborted);
            h.documents.written_deferred.remove(&doc);
            h.modules.classic.open_write_bytes.remove(&doc);
        }
        if frame.is_some() { h.abort_frame_requests(doc); }
        h.actions.push(HostAction::WindowStop(frame));
        Ok(JsValue::UNDEFINED)
    });

    reflected_attrs!(vm, html_el, get_bool, set_presence; "inert" => "inert");

    accessor(vm, h.bootstrap_root_proto("HTMLSelectElement"), "length",
        Some(|cx, t, _| collection_length(cx, t, LiveCollectionKind::Options)),
        Some(set_select_length));

    // HTMLInputElement & HTMLTextAreaElement text selection API
    for iface in ["HTMLInputElement", "HTMLTextAreaElement"] {
        let p = h.bootstrap_root_proto(iface);
        reflected_attrs!(vm, p, text_sel_get, text_sel_set;
            "selectionStart" => SelectionField::Start,
            "selectionEnd" => SelectionField::End,
            "selectionDirection" => SelectionField::Direction);
        method(vm, p, "setSelectionRange", 2, set_selection_range);
        method(vm, p, "setRangeText", 1, set_range_text);
        method(vm, p, "select", 0, select_all);
    }
}

fn collection_length(cx: &mut JsContext, t: JsValue, kind: LiveCollectionKind) -> JsResult<JsValue> {
    let (_, h, root) = node_parts(cx, t)?;
    let nodes = eval_collection(h, &LiveCollection { root, kind });
    Ok(JsValue::number(nodes.len() as f64))
}

/// Shows (`Some(true)`), hides or toggles a popover, firing `beforetoggle`; returns whether
/// it is showing afterwards.
fn set_popover(cx: &mut JsContext, t: JsValue, force: Option<bool>) -> JsResult<JsValue> {
    let (n, was_open, open) = with_dom_node(cx, t, |vm, h, n| {
        if !h.page.dom.has_attr(n, "popover") {
            return Err(h.dom_exception(vm, "NotSupportedError", "Element is not a popover"));
        }
        let was_open = h.media.open_popovers.contains(&n);
        let open = force.unwrap_or(!was_open);
        if open && !h.is_in_active_doc(n) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Disconnected popover"));
        }
        Ok((n, was_open, open))
    })?;
    if was_open == open { return Ok(JsValue::from_bool(open)); }
    let state = |open| if open { "open" } else { "closed" };
    let (target, event) = with_host(cx, |vm, h| {
        let target = h.wrap_node(vm, n);
        let live = crate::events_js::LiveEvent::new("beforetoggle", false, open, JsValue::NULL);
        let event = h.new_event(vm, "ToggleEvent", live).1;
        for (name, value) in [("oldState", state(was_open)), ("newState", state(open))] {
            let value = vm.new_string(value);
            field(vm, event.as_obj().expect("an event object"), name, value);
        }
        Ok((target, event))
    })?;
    if !crate::events_js::dispatch(cx, target, event)? { return Ok(JsValue::from_bool(was_open)); }
    let (_, h) = host_parts(cx)?;
    if open { h.media.open_popovers.insert(n); } else { h.media.open_popovers.remove(&n); }
    h.dirty.style = true;
    Ok(JsValue::from_bool(open))
}

fn table_col(cx: &mut JsContext, t: JsValue, kind: LiveCollectionKind) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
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
}

fn table_first(cx: &mut JsContext, t: JsValue, tag: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    let found = h.page.dom.children(n).find(|&c| h.page.dom.element_data(c).is_some_and(|e| e.is_html(tag)));
    Ok(found.map_or(JsValue::NULL, |c| h.wrap_node(vm, c)))
}

fn delete_row(cx: &mut JsContext, t: JsValue, a: &[JsValue], is_table: bool) -> JsResult<JsValue> {
    let idx = cx.to_int32(arg(a, 0))?;
    let res = with_dom_node(cx, t, |vm, h, n| {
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
    let res = with_dom_node(cx, t, |vm, h, n| {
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
    let res = with_dom_node(cx, t, |vm, h, n| {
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
    let res = with_dom_node(cx, t, |vm, h, n| {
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
        let kind = input_type_name(e);
        if matches!(kind, "hidden" | "button" | "submit" | "reset" | "image" | "range" | "color") {
            return false;
        }
        if kind == "checkbox" {
            return e.attr("required").is_some() && !is_checked(e);
        }
        if kind == "file" {
            return e.attr("required").is_some() && h.attrs.chosen_files.get(&n).is_none_or(|c| c.is_empty());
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
                    && input_type_name(ce) == "radio"
                    && ce.attr("name") == Some(name)
                    && form_owner(dom, doc, c) == owner
                {
                    if ce.attr("required").is_some() { any_required = true; }
                    if is_checked(ce) { any_checked = true; }
                }
            }
            return any_required && !any_checked;
        }
        return e.attr("required").is_some() && sanitize(e, kind, control_value(dom, n)).is_empty();
    }
    if e.is_html("textarea") {
        return e.attr("required").is_some() && control_value(dom, n).is_empty();
    }
    if e.is_html("select") {
        if e.attr("required").is_none() { return false; }
        let opts = eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::Options });
        // Without a recorded selection the options' `selected` attributes hold.
        let recorded = e.form.as_ref().is_some_and(|f| f.value.is_some());
        let selected = opts.iter().copied().find(|&o| {
            h.attrs.option_selected.get(&o).copied().filter(|_| recorded).unwrap_or_else(|| dom.has_attr(o, "selected"))
        });
        // Nothing selected yet: a single select shows its first option.
        let first = selected.or_else(|| opts.first().copied().filter(|_| !recorded && is_single_select(dom, n)));
        let Some(first) = first else { return true };
        // A selected placeholder label option counts as missing.
        return is_single_select(dom, n) && opts.first() == Some(&first) && dom.parent(first) == Some(n)
            && option_value(dom, first).is_empty();
    }
    false
}

// ----- constraint validation -----

pub(crate) const VALIDITY_FLAGS: [(&str, &str); 10] = [
    ("valueMissing", "Please fill out this field."),
    ("typeMismatch", "Please enter a value of the right type."),
    ("patternMismatch", "Please match the requested format."),
    ("tooLong", "Please shorten this text."),
    ("tooShort", "Please lengthen this text."),
    ("rangeUnderflow", "Value is below the minimum."),
    ("rangeOverflow", "Value is above the maximum."),
    ("stepMismatch", "Please enter a valid value."),
    ("badInput", "Please enter a number."),
    ("customError", ""),
];
const CUSTOM_ERROR: u16 = 1 << 9;
const VALIDITY_SLOT: &str = "\0validity";
const VALIDITY_OWNER: &str = "\0owner";
const OPTIONS_SLOT: &str = "\0options";

/// True when `n` is a candidate for constraint validation.
pub(crate) fn will_validate(dom: &Dom, n: NodeId) -> bool {
    let Some(e) = dom.element_data(n) else { return false };
    let candidate = if e.is_html("input") {
        !matches!(input_type_name(e), "hidden" | "reset" | "button")
    } else if e.is_html("button") {
        crate::form_build::button_type(e) == "submit"
    } else {
        e.is_html("select") || e.is_html("textarea") || e.form_associated
    };
    candidate && !is_disabled(dom, n)
        && !((e.is_html("input") || e.is_html("textarea") || e.form_associated) && e.attr("readonly").is_some())
        && !dom.ancestors(n).any(|a| dom.is_element(a, Namespace::Html, "datalist"))
}

fn is_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else { return false };
    !local.is_empty()
        && local.bytes().all(|b| b.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(&b))
        && domain.split('.').all(|l| {
            !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Whether `value` fails the `pattern` attribute; an invalid pattern is ignored.
fn pattern_mismatch(pattern: &str, value: &str) -> bool {
    if makepad_js::regexp::compile(pattern, "v").is_err() { return false; }
    let Ok(re) = makepad_js::regexp::compile(&format!("^(?:{pattern})$"), "v") else { return false };
    let mut fuel = 10_000_000;
    matches!(makepad_js::regexp::exec::exec(&re, value, 0, &mut fuel), Ok(None))
}

/// The `ValidityState` flags of `n`, one bit per [`VALIDITY_FLAGS`] entry.
pub(crate) fn validity_bits(h: &WebHost, n: NodeId) -> u16 {
    let dom = &h.page.dom;
    if let Some(internals) = h.custom_elements.internals.get(&n) { return internals.validity; }
    let custom = if h.attrs.custom_validity.contains_key(&n) { CUSTOM_ERROR } else { 0 };
    let Some(e) = dom.element_data(n) else { return custom };
    let mut bits = custom | u16::from(value_missing(dom, h, n));
    let kind = if e.is_html("input") { input_type_name(e) } else { return bits };
    let raw = control_value(dom, n);
    let entered = !raw.is_empty();
    let value = sanitize(e, kind, raw);
    if value.is_empty() {
        if kind == "number" && entered { bits |= 1 << 8; }
        return bits;
    }
    let mismatch = match kind {
        "email" if e.attr("multiple").is_some() => !value.split(',').all(is_email),
        "email" => !is_email(&value),
        "url" => makepad_web_net::Url::parse(&value).is_err(),
        _ => false,
    };
    if mismatch { bits |= 1 << 1; }
    if matches!(kind, "text" | "search" | "url" | "tel" | "email" | "password") {
        if let Some(pattern) = e.attr("pattern") {
            let fails = if kind == "email" && e.attr("multiple").is_some() {
                value.split(',').any(|part| pattern_mismatch(pattern, part))
            } else {
                pattern_mismatch(pattern, &value)
            };
            if fails { bits |= 1 << 2; }
        }
    }
    if let (Some(range), Some(v)) = (StepRange::of(e, kind), value_to_number(kind, &value)) {
        // A `time` range with `min` above `max` wraps midnight.
        match (range.min, range.max) {
            (Some(min), Some(max)) if kind == "time" && min > max => {
                if v > max && v < min { bits |= 3 << 5; }
            }
            (min, max) => {
                if min.is_some_and(|min| v < min) { bits |= 1 << 5; }
                if max.is_some_and(|max| v > max) { bits |= 1 << 6; }
            }
        }
        if range.mismatch(v) { bits |= 1 << 7; }
    }
    bits
}

fn validity_node(cx: &mut JsContext, t: JsValue) -> JsResult<NodeId> {
    let atom = cx.vm.atoms.intern(VALIDITY_OWNER);
    let element = t.as_obj().and_then(|o| cx.vm.get_own(o, atom))
        .map(|_| cx.get_v(t, atom)).transpose()?
        .ok_or_else(|| cx.vm.type_error("Illegal invocation"))?;
    node_receiver(cx, element)
}

fn validity_flag(cx: &mut JsContext, t: JsValue, mask: u16) -> JsResult<JsValue> {
    let n = validity_node(cx, t)?;
    with_host(cx, |_, h| Ok(JsValue::from_bool(validity_bits(h, n) & mask != 0)))
}

/// `el.validity`: one live object per element, kept on the element's wrapper.
pub(crate) fn control_validity(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let slot = cx.vm.atoms.intern(VALIDITY_SLOT);
    let Some(element) = t.as_obj() else { return Err(cx.vm.type_error("Illegal invocation")) };
    if cx.vm.get_own(element, slot).is_some() { return cx.get_v(t, slot); }
    with_host(cx, |vm, h| h.node(vm, t, HostClass::Node).map(|_| ()))?;
    let global = JsValue::from_obj(cx.vm.global);
    let ctor = prop(cx, global, "ValidityState")?;
    let proto = prop(cx, ctor, "prototype")?.as_obj();
    let state = cx.vm.alloc_ordinary(proto);
    let owner = cx.vm.atoms.intern(VALIDITY_OWNER);
    cx.vm.define_value(state, owner, t, PropFlags::HIDDEN);
    cx.vm.define_value(element, slot, JsValue::from_obj(state), PropFlags::HIDDEN);
    Ok(JsValue::from_obj(state))
}

fn validity_constructor(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Err(cx.vm.type_error("Illegal constructor"))
}

/// Fires `invalid` at `n`; true when the event was not cancelled.
fn fire_invalid(cx: &mut JsContext, n: NodeId) -> JsResult<bool> {
    let (target, event) = with_host(cx, |vm, h| {
        let target = h.wrap_node(vm, n);
        let live = crate::events_js::LiveEvent::new("invalid", false, true, JsValue::NULL);
        Ok((target, h.new_event(vm, "Event", live).1))
    })?;
    crate::events_js::dispatch(cx, target, event)
}

/// `checkValidity()` and `reportValidity()` of a control or a form.
pub(crate) fn check_validity(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let invalid: Vec<NodeId> = with_dom_node(cx, t, |_, h, n| {
        let controls = if h.page.dom.is_element(n, Namespace::Html, "form") {
            eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::Elements }).to_vec()
        } else {
            vec![n]
        };
        Ok(controls.into_iter().filter(|&c| will_validate(&h.page.dom, c) && validity_bits(h, c) != 0).collect())
    })?;
    for &n in &invalid { fire_invalid(cx, n)?; }
    Ok(JsValue::from_bool(invalid.is_empty()))
}

fn install_validation(vm: &mut Vm, h: &WebHost) {
    let proto = vm.alloc_ordinary(Some(vm.realm.object_proto));
    let ctor = vm.new_native_fn("ValidityState", 0, validity_constructor, true);
    field(vm, vm.global, "ValidityState", JsValue::from_obj(ctor));
    field(vm, ctor.into(), "prototype", JsValue::from_obj(proto));
    field(vm, proto, "constructor", JsValue::from_obj(ctor));
    vm.define_tag(proto, "ValidityState");
    macro_rules! flags {
        ($($i:literal),+) => { $(accessor(vm, proto, VALIDITY_FLAGS[$i].0,
            Some(|cx, t, _| validity_flag(cx, t, 1 << $i)), None);)+ };
    }
    flags!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9);
    accessor(vm, proto, "valid", Some(|cx, t, _| {
        let n = validity_node(cx, t)?;
        with_host(cx, |_, h| Ok(JsValue::from_bool(validity_bits(h, n) == 0)))
    }), None);

    let form = h.bootstrap_root_proto("HTMLFormElement");
    method(vm, form, "checkValidity", 0, check_validity);
    method(vm, form, "reportValidity", 0, check_validity);
    for iface in ["HTMLInputElement", "HTMLSelectElement", "HTMLTextAreaElement", "HTMLButtonElement",
                  "HTMLFieldSetElement", "HTMLOutputElement", "HTMLObjectElement"] {
        let p = h.bootstrap_root_proto(iface);
        method(vm, p, "checkValidity", 0, check_validity);
        method(vm, p, "reportValidity", 0, check_validity);
        accessor(vm, p, "validity", Some(control_validity), None);
        accessor(vm, p, "willValidate", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
            Ok(JsValue::from_bool(will_validate(&h.page.dom, n)))
        })), None);
        accessor(vm, p, "validationMessage", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
            let bits = if will_validate(&h.page.dom, n) { validity_bits(h, n) } else { 0 };
            let message = match h.attrs.custom_validity.get(&n) {
                Some(custom) if bits != 0 => custom.as_str(),
                _ if bits != 0 => VALIDITY_FLAGS[bits.trailing_zeros() as usize].1,
                _ => "",
            };
            Ok(vm.new_string(message))
        })), None);
        method(vm, p, "setCustomValidity", 1, |cx, t, a| {
            if a.is_empty() { return Err(cx.vm.type_error("setCustomValidity requires 1 argument")); }
            let message = cx.to_string(a[0])?;
            let (_, h, n) = node_parts(cx, t)?;
            if message.is_empty() {
                h.attrs.custom_validity.remove(&n);
            } else {
                h.attrs.custom_validity.insert(n, message.to_string());
            }
            h.dirty.style = true;
            Ok(JsValue::UNDEFINED)
        });
    }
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

pub(crate) fn supports_text_selection(dom: &Dom, n: NodeId) -> bool {
    dom.element_data(n).is_some_and(|e| {
        e.is_html("textarea")
            || (e.is_html("input")
                && matches!(input_type_name(e), "text" | "search" | "url" | "tel" | "password"))
    })
}

fn text_sel_len(dom: &Dom, n: NodeId) -> usize {
    crate::tree_build::control_value(dom, n).encode_utf16().count()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectionField { Start, End, Direction }

fn text_sel_get(cx: &mut JsContext, t: JsValue, field: SelectionField) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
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
    Ok(match field {
        SelectionField::Start => JsValue::number(start as f64),
        SelectionField::End => JsValue::number(end as f64),
        SelectionField::Direction => vm.new_string(dir),
    })
}

fn selection_direction(value: &str) -> &'static str {
    match value {
        "forward" => "forward",
        "backward" => "backward",
        _ => "none",
    }
}

fn text_sel_set(cx: &mut JsContext, t: JsValue, field: SelectionField, v: JsValue) -> JsResult<JsValue> {
    let direction = if field == SelectionField::Direction { selection_direction(&cx.to_string(v)?) } else { "none" };
    let offset = if field == SelectionField::Direction || v.is_nullish() { 0 } else { cx.to_uint32(v)? as usize };
    let (vm, h, n) = node_parts(cx, t)?;
    check_text_selection(vm, h, n)?;
    let (mut start, mut end, mut dir) = h.attrs.text_selection.get(&n).copied().unwrap_or((0, 0, "none"));
    match field {
        SelectionField::Start => {
            start = offset.min(text_sel_len(&h.page.dom, n));
            end = end.max(start);
        }
        SelectionField::End => {
            end = offset.min(text_sel_len(&h.page.dom, n));
            start = start.min(end);
        }
        SelectionField::Direction => dir = direction,
    }
    apply_selection(h, n, start, end, dir);
    Ok(JsValue::UNDEFINED)
}

fn check_text_selection(vm: &mut Vm, h: &mut WebHost, n: NodeId) -> JsResult<()> {
    if !supports_text_selection(&h.page.dom, n) {
        return Err(h.dom_exception(vm, "InvalidStateError", "Element does not support selection"));
    }
    Ok(())
}

/// Records the selection and moves the caret of `n`, when it has focus, to the focus end of its new selection (its start
/// when backward): the selection is in UTF-16 units, the caret in chars.
fn apply_selection(h: &mut WebHost, n: NodeId, start: usize, end: usize, dir: &'static str) {
    h.attrs.text_selection.insert(n, (start, end, dir));
    if h.input.focus != Some(n) {
        return;
    }
    let value = crate::tree_build::control_value(&h.page.dom, n);
    let at = if dir == "backward" { start } else { end };
    h.input.caret = value[..crate::editable::byte_at16(&value, at)].chars().count();
    crate::form_build::show_control(h, n);
}

fn set_selection_range(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.len() < 2 {
        return Err(cx.vm.type_error("setSelectionRange requires 2 arguments"));
    }
    let start = cx.to_uint32(a[0])? as usize;
    let end = cx.to_uint32(a[1])? as usize;
    let dir = if arg(a, 2).is_undefined() { "none" } else { selection_direction(&cx.to_string(a[2])?) };
    let (vm, h, n) = node_parts(cx, t)?;
    check_text_selection(vm, h, n)?;
    let len = text_sel_len(&h.page.dom, n);
    let end = end.min(len);
    let start = start.min(end);
    apply_selection(h, n, start, end, dir);
    Ok(JsValue::UNDEFINED)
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
    let opts = options_of(h, select);
    // Keep the preferred selected option, otherwise the last selected in tree order.
    let mut selected = None;
    for &opt in opts.iter() {
        let on = h.attrs.option_selected.entry(opt).or_insert_with(|| h.page.dom.has_attr(opt, "selected"));
        if !*on { continue; }
        if let Some(previous) = selected {
            if preferred == Some(previous) {
                *on = false;
                continue;
            }
            h.attrs.option_selected.insert(previous, false);
        }
        selected = Some(opt);
    }
    if selected.is_none() {
        if let Some(&first_enabled) = opts.iter().find(|&&o| !is_disabled(&h.page.dom, o)) {
            h.attrs.option_selected.insert(first_enabled, true);
        }
    }
    record_selection(h, select);
}

/// What `form.value` holds for a `select` whose user or script left nothing selected.
const NOTHING_SELECTED: &str = "\0";

/// Records the selection in the `select`'s form state, which rendering and submission read.
/// A cleared form state (no record) means the form was reset.
fn record_selection(h: &mut WebHost, select: NodeId) {
    let value = options_of(h, select).iter().copied()
        .find(|o| h.attrs.option_selected.get(o).copied().unwrap_or(false))
        .map_or_else(|| NOTHING_SELECTED.to_string(), |o| option_value(&h.page.dom, o));
    let recorded = h.page.dom.element_data(select).and_then(|d| d.form.as_ref()).and_then(|f| f.value.as_deref());
    if recorded == Some(value.as_str()) { return; }
    if let Some(form) = h.page.dom.form_state_mut(select) {
        form.value = Some(value);
    }
}

/// Brings the selectedness of a `select`'s options up to date with what the user picked, or
/// with a form reset.
fn sync_selectedness(h: &mut WebHost, select: NodeId) {
    let opts = options_of(h, select);
    let recorded = h.page.dom.element_data(select).and_then(|d| d.form.as_ref()).and_then(|f| f.value.as_deref());
    let Some(recorded) = recorded else {
        for &opt in opts.iter() { h.attrs.option_selected.remove(&opt); }
        ensure_select_reset(h, select, None);
        return;
    };
    let is_selected = |o: &NodeId| h.attrs.option_selected.get(o).copied().unwrap_or(false);
    if recorded == NOTHING_SELECTED || opts.iter().any(|o| is_selected(o) && option_value(&h.page.dom, *o) == recorded) {
        return;
    }
    // The user picked another option.
    if let Some(picked) = opts.iter().copied().find(|&o| option_value(&h.page.dom, o) == recorded) {
        for &opt in opts.iter() { h.attrs.option_selected.insert(opt, opt == picked); }
    }
}

pub(crate) fn option_is_selected(h: &mut WebHost, opt: NodeId) -> bool {
    if let Some(select) = enclosing_select(&h.page.dom, opt) {
        sync_selectedness(h, select);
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
                for &o in opts.iter() {
                    h.attrs.option_selected.insert(o, o == opt);
                }
            }
        }
    }
    if let Some(select) = enclosing_select(&h.page.dom, opt) {
        record_selection(h, select);
        show_selection(h, select);
    }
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

// ----- reflected attributes -----

fn set_content_attr(cx: &mut JsContext, t: JsValue, attr: &str, value: Option<&str>) -> JsResult<JsValue> {
    let done = with_dom_node(cx, t, |_, h, n| {
        h.change_plain_attr(n, attr, value);
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, done)
}

pub(crate) fn get_string(cx: &mut JsContext, t: JsValue, attr: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    Ok(vm.new_string(h.page.dom.get_attr(n, attr).unwrap_or("")))
}

pub(crate) fn set_string(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let value = cx.to_string(v)?;
    set_content_attr(cx, t, attr, Some(&value))
}

pub(crate) fn get_bool(cx: &mut JsContext, t: JsValue, attr: &str) -> JsResult<JsValue> {
    with_dom_node(cx, t, |_, h, n| Ok(JsValue::from_bool(h.page.dom.has_attr(n, attr))))
}

/// Global presence attributes have CE reactions but no element-specific change hook.
pub(crate) fn set_presence(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let on = cx.vm.truthy(v);
    with_dom_node(cx, t, |_, h, n| {
        ce_attr(h, n, attr, on.then_some(""));
        Ok(())
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

pub(crate) fn set_bool(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let on = cx.vm.truthy(v);
    set_content_attr(cx, t, attr, on.then_some(""))
}

/// An enumerated attribute limited to `keywords`; `missing` and `invalid` are its defaults.
pub(crate) fn get_keyword(cx: &mut JsContext, t: JsValue, attr: &str, keywords: &[&str], missing: &str, invalid: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    Ok(vm.new_string(keyword(h.page.dom.get_attr(n, attr), keywords, missing, invalid)))
}

pub(crate) fn keyword<'a>(value: Option<&str>, keywords: &[&'a str], missing: &'a str, invalid: &'a str) -> &'a str {
    let Some(value) = value else { return missing };
    keywords.iter().find(|k| value.eq_ignore_ascii_case(k)).copied().unwrap_or(invalid)
}

/// The HTML rules for parsing integers.
pub(crate) fn parse_integer(s: &str) -> Option<i64> {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (negative, digits) = s.strip_prefix('-').map_or((false, s.strip_prefix('+').unwrap_or(s)), |d| (true, d));
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let n: i64 = digits[..end].parse().ok()?;
    Some(if negative { -n } else { n })
}

/// A reflected `long` / `unsigned long` kept within `min..=max`: out of range clamps when
/// `clamp`, and reads `default` otherwise.
fn get_integer(cx: &mut JsContext, t: JsValue, attr: &str, default: i64, min: i64, max: i64, clamp: bool) -> JsResult<JsValue> {
    let (_, h, n) = node_parts(cx, t)?;
    let value = h.page.dom.get_attr(n, attr).and_then(parse_integer)
        .and_then(|v| if (min..=max).contains(&v) { Some(v) } else { (clamp && v >= 0).then(|| v.clamp(min, max)) })
        .unwrap_or(default);
    Ok(JsValue::number(value as f64))
}

/// Reflected unsigned long attributes use the HTML range 0..=2^31-1.
pub(crate) fn parse_unsigned(raw: &str) -> Option<u32> {
    parse_integer(raw).filter(|v| (0..=i64::from(i32::MAX)).contains(v)).map(|v| v as u32)
}

pub(crate) fn unsigned_or(n: u32, default: u32) -> u32 {
    if n > i32::MAX as u32 { default } else { n }
}

pub(crate) fn set_unsigned(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue, default: u32) -> JsResult<JsValue> {
    let n = cx.to_uint32(v)?;
    let n = unsigned_or(n, default);
    set_content_attr(cx, t, attr, Some(&CompactStr::from(format_args!("{n}"))))
}

/// The same content attribute can have different IDL conversions on different
/// interfaces (for example, table.border and img.border).
enum Reflection {
    Text,
    NullToEmpty,
    Url,
    Boolean,
    Long(i32),
    Unsigned(u32),
    PositiveUnsigned(u32),
    Keywords(&'static [&'static str], &'static str),
    CrossOrigin,
}

type Attribute = (&'static str, &'static str, Reflection);

fn reflected_get(cx: &mut JsContext, t: JsValue, (interface, attr, kind): Attribute) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    if !crate::html_interfaces::implements(h, n, interface) { return Err(vm.type_error("Illegal invocation")); }
    let raw = h.page.dom.get_attr(n, attr);
    Ok(match kind {
        Reflection::Text | Reflection::NullToEmpty => vm.new_string(raw.unwrap_or("")),
        Reflection::Boolean => JsValue::from_bool(raw.is_some()),
        Reflection::Url => vm.new_string(&crate::elem_bindings::reflected_url(h, n, attr)),
        Reflection::Long(default) => JsValue::from_i32(raw.and_then(parse_integer)
            .and_then(|n| i32::try_from(n).ok()).unwrap_or(default)),
        Reflection::Unsigned(default) => JsValue::number(f64::from(raw.and_then(parse_unsigned).unwrap_or(default))),
        Reflection::PositiveUnsigned(default) => JsValue::number(f64::from(raw.and_then(parse_unsigned).filter(|&n| n != 0).unwrap_or(default))),
        Reflection::Keywords(keys, default) => vm.new_string(keyword(raw, keys, default, default)),
        Reflection::CrossOrigin => raw.map_or(JsValue::NULL, |s| vm.new_string(
            if s.eq_ignore_ascii_case("use-credentials") { "use-credentials" } else { "anonymous" })),
    })
}

fn reflected_set(cx: &mut JsContext, t: JsValue, (interface, attr, kind): Attribute, value: JsValue) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    if !crate::html_interfaces::implements(h, n, interface) { return Err(vm.type_error("Illegal invocation")); }
    match kind {
        Reflection::Boolean => set_bool(cx, t, attr, value),
        Reflection::NullToEmpty if value.is_null() => set_content_attr(cx, t, attr, Some("")),
        Reflection::CrossOrigin if value.is_nullish() => set_content_attr(cx, t, attr, None),
        Reflection::Long(_) => {
            let number = cx.to_int32(value)?;
            set_content_attr(cx, t, attr, Some(&CompactStr::from(format_args!("{number}"))))
        }
        Reflection::Unsigned(default) => set_unsigned(cx, t, attr, value, default),
        Reflection::PositiveUnsigned(default) => {
            let n = cx.to_uint32(value)?;
            let n = if n == 0 { default } else { unsigned_or(n, default) };
            set_content_attr(cx, t, attr, Some(&CompactStr::from(format_args!("{n}"))))
        }
        _ => set_string(cx, t, attr, value),
    }
}

fn install_reflections(vm: &mut Vm, h: &WebHost) {
    use Reflection::*;
    macro_rules! attrs {
        (@key $name:literal) => { $name };
        (@key $name:literal $attr:literal) => { $attr };
        ($interface:literal | $($more:literal)|+; $($fields:tt)+) => {{
            attrs!($interface; $($fields)+);
            attrs!($($more)|+; $($fields)+);
        }};
        ($interface:literal; $($name:literal $(as $attr:literal)? => $kind:expr),+ $(,)?) => {
            reflected_attrs!(vm, h.bootstrap_root_proto($interface), reflected_get, reflected_set;
                $($name => ($interface, attrs!(@key $name $($attr)?), $kind)),+)
        };
    }

    attrs!("HTMLHtmlElement"; "version" => Text);
    attrs!("HTMLBaseElement"; "target" => Text);
    attrs!("HTMLMetaElement"; "httpEquiv" as "http-equiv" => Text, "media" => Text, "scheme" => Text);
    attrs!("HTMLScriptElement"; "charset" => Text, "event" => Text, "htmlFor" as "for" => Text, "type" => Text);
    attrs!("HTMLStyleElement"; "type" => Text);
    attrs!("HTMLTemplateElement"; "htmlFor" as "for" => Text, "sanitize" => Text);
    attrs!("HTMLLinkElement"; "rel" => Text, "charset" => Text, "rev" => Text, "target" => Text);
    attrs!("HTMLAnchorElement" | "HTMLAreaElement" | "HTMLLinkElement"; "hreflang" => Text, "type" => Text);
    attrs!("HTMLAnchorElement" | "HTMLAreaElement"; "target" => Text, "download" => Text, "rel" => Text, "ping" => Text);
    attrs!("HTMLAnchorElement"; "coords" => Text, "charset" => Text, "name" => Text, "rev" => Text, "shape" => Text);
    attrs!("HTMLAnchorElement" | "HTMLAreaElement" | "HTMLImageElement" | "HTMLIFrameElement" | "HTMLLinkElement" | "HTMLScriptElement";
        "referrerPolicy" as "referrerpolicy" => Keywords(REFERRER_POLICIES, ""));
    attrs!("HTMLImageElement" | "HTMLLinkElement" | "HTMLMediaElement" | "HTMLScriptElement";
        "crossOrigin" as "crossorigin" => CrossOrigin);

    attrs!("HTMLBodyElement"; "text" => NullToEmpty, "link" => NullToEmpty, "vLink" as "vlink" => NullToEmpty,
        "aLink" as "alink" => NullToEmpty, "bgColor" as "bgcolor" => NullToEmpty, "background" => Text);
    attrs!("HTMLDataElement"; "value" => Text);
    attrs!("HTMLTimeElement" | "HTMLModElement"; "dateTime" as "datetime" => Text);
    attrs!("HTMLQuoteElement" | "HTMLModElement"; "cite" => Url);
    attrs!("HTMLBRElement"; "clear" => Text);
    attrs!("HTMLHRElement"; "color" => Text, "noShade" as "noshade" => Boolean, "size" => Text, "width" => Text);
    attrs!("HTMLPreElement"; "width" => Long(0));
    attrs!("HTMLOListElement"; "reversed" => Boolean, "start" => Long(1));
    attrs!("HTMLLIElement"; "value" => Long(0));
    attrs!("HTMLLIElement" | "HTMLOListElement" | "HTMLUListElement"; "type" => Text);
    attrs!("HTMLDirectoryElement" | "HTMLDListElement" | "HTMLMenuElement" | "HTMLOListElement" | "HTMLUListElement";
        "compact" => Boolean);
    attrs!("HTMLDivElement" | "HTMLHeadingElement" | "HTMLHRElement" | "HTMLParagraphElement" |
        "HTMLInputElement" | "HTMLLegendElement" | "HTMLImageElement" | "HTMLIFrameElement" |
        "HTMLEmbedElement" | "HTMLObjectElement" | "HTMLTableCaptionElement" | "HTMLTableElement"; "align" => Text);
    attrs!("HTMLInputElement"; "switch" => Boolean, "useMap" as "usemap" => Text);
    attrs!("HTMLOptGroupElement"; "label" => Text);
    attrs!("HTMLMapElement" | "HTMLInputElement" | "HTMLButtonElement" | "HTMLSelectElement" | "HTMLTextAreaElement" |
        "HTMLOutputElement" | "HTMLFieldSetElement" | "HTMLDetailsElement"; "name" => Text);
    attrs!("HTMLTextAreaElement"; "rows" => PositiveUnsigned(2), "cols" => PositiveUnsigned(20));

    attrs!("HTMLTableElement"; "border" => Text, "frame" => Text, "rules" => Text, "summary" => Text, "width" => Text,
        "cellPadding" as "cellpadding" => NullToEmpty, "cellSpacing" as "cellspacing" => NullToEmpty);
    attrs!("HTMLTableColElement" | "HTMLTableSectionElement" | "HTMLTableRowElement" | "HTMLTableCellElement";
        "align" => Text, "ch" as "char" => Text, "chOff" as "charoff" => Text, "vAlign" as "valign" => Text);
    attrs!("HTMLTableElement" | "HTMLTableRowElement" | "HTMLTableCellElement"; "bgColor" as "bgcolor" => NullToEmpty);
    attrs!("HTMLTableColElement"; "width" => Text);
    attrs!("HTMLTableCellElement"; "axis" => Text, "height" => Text, "width" => Text, "noWrap" as "nowrap" => Boolean);

    attrs!("HTMLImageElement" | "HTMLIFrameElement" | "HTMLMediaElement"; "loading" => Keywords(&["lazy", "eager"], "eager"));
    attrs!("HTMLImageElement"; "decoding" => Keywords(&["sync", "async", "auto"], "auto"), "isMap" as "ismap" => Boolean,
        "lowsrc" => Url, "name" => Text);
    attrs!("HTMLImageElement" | "HTMLObjectElement"; "border" => NullToEmpty);
    attrs!("HTMLImageElement" | "HTMLEmbedElement" | "HTMLObjectElement" | "HTMLInputElement" | "HTMLMarqueeElement";
        "hspace" => Unsigned(0), "vspace" => Unsigned(0));
    attrs!("HTMLImageElement" | "HTMLIFrameElement" | "HTMLFrameElement"; "longDesc" as "longdesc" => Url);
    attrs!("HTMLIFrameElement"; "allowFullscreen" as "allowfullscreen" => Boolean);
    attrs!("HTMLIFrameElement" | "HTMLFrameElement"; "scrolling" => Text, "name" => Text,
        "marginHeight" as "marginheight" => NullToEmpty, "marginWidth" as "marginwidth" => NullToEmpty);
    attrs!("HTMLFrameElement"; "frameBorder" as "frameborder" => Text, "noResize" as "noresize" => Boolean);
    attrs!("HTMLFrameSetElement"; "cols" => Text, "rows" => Text);
    attrs!("HTMLEmbedElement" | "HTMLObjectElement"; "width" => Text, "height" => Text, "type" => Text, "name" => Text);
    attrs!("HTMLObjectElement"; "archive" => Text, "code" => Text, "declare" => Boolean, "standby" => Text,
        "codeBase" as "codebase" => Url, "codeType" as "codetype" => Text);
    attrs!("HTMLParamElement"; "name" => Text, "value" => Text, "type" => Text, "valueType" as "valuetype" => Text);
    attrs!("HTMLVideoElement"; "width" => Unsigned(0), "height" => Unsigned(0), "playsInline" as "playsinline" => Boolean);
    attrs!("HTMLFontElement"; "color" => NullToEmpty, "face" => Text, "size" => Text);
    attrs!("HTMLMarqueeElement"; "behavior" => Text, "direction" => Text, "bgColor" as "bgcolor" => Text,
        "height" => Text, "width" => Text, "trueSpeed" as "truespeed" => Boolean,
        "scrollAmount" as "scrollamount" => Unsigned(6), "scrollDelay" as "scrolldelay" => Unsigned(85));
}

// ----- controls -----

fn input_kind(h: &WebHost, n: NodeId) -> &'static str {
    h.page.dom.element_data(n).map_or("text", input_type_name)
}

/// `input.value`: the value mode's string, sanitized.
fn input_value(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    let Some(e) = h.page.dom.element_data(n) else { return Ok(vm.new_string("")) };
    let kind = input_type_name(e);
    if kind == "file" {
        let name = h.attrs.chosen_files.get(&n).and_then(|c| c.first_name());
        return Ok(vm.new_string(&name.map_or(String::new(), |name| format!("C:\\fakepath\\{name}"))));
    }
    Ok(vm.new_string(&sanitize(e, kind, control_value(&h.page.dom, n))))
}

fn set_input_value(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    let value = if v.is_null() { String::new() } else { cx.to_string(v)?.to_string() };
    assign_input_value(cx, t, value)
}

fn assign_input_value(cx: &mut JsContext, t: JsValue, value: String) -> JsResult<JsValue> {
    let done = with_dom_node(cx, t, |vm, h, n| {
        if input_kind(h, n) == "file" {
            if !value.is_empty() {
                return Err(h.dom_exception(vm, "InvalidStateError", "A file input's value can only be cleared"));
            }
            h.dirty.style |= h.attrs.chosen_files.remove(&n).is_some();
            return Ok(JsValue::UNDEFINED);
        }
        crate::form_build::assign_value(h, n, value);
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, done)
}

/// The state and `valueAsNumber` of an input.
fn numeric_value(cx: &mut JsContext, t: JsValue) -> JsResult<(&'static str, f64)> {
    let (_, h, n) = node_parts(cx, t)?;
    let kind = input_kind(h, n);
    let value = h.page.dom.element_data(n)
        .map(|e| sanitize(e, kind, control_value(&h.page.dom, n))).unwrap_or_default();
    let number = value_to_number(kind, &value).unwrap_or(f64::NAN);
    Ok((kind, number))
}

fn is_numeric_kind(kind: &str) -> bool {
    matches!(kind, "date" | "month" | "week" | "time" | "datetime-local" | "number" | "range")
}

fn invalid_state(cx: &mut JsContext, message: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "InvalidStateError", message)))
}

fn set_value_as_number(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let n = cx.to_number(arg(a, 0))?;
    if n.is_infinite() { return Err(cx.vm.type_error("valueAsNumber must be finite")); }
    let (kind, _) = numeric_value(cx, t)?;
    if !is_numeric_kind(kind) { return invalid_state(cx, "valueAsNumber does not apply"); }
    assign_input_value(cx, t, number_to_value(kind, n).unwrap_or_default())
}

fn value_as_date(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (kind, number) = numeric_value(cx, t)?;
    if !matches!(kind, "date" | "month" | "week" | "time") || number.is_nan() { return Ok(JsValue::NULL); }
    let time = if kind == "month" {
        number_to_value("month", number).and_then(|m| value_to_number("date", &format!("{m}-01"))).unwrap_or(f64::NAN)
    } else {
        number
    };
    Ok(JsValue::from_obj(cx.vm.alloc_date(time)))
}

fn set_value_as_date(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(a, 0);
    let time = match v.as_obj() {
        Some(o) => Some(cx.vm.date_value(o).ok_or_else(|| cx.vm.type_error("Expected a Date"))?),
        None if v.is_nullish() => None,
        None => return Err(cx.vm.type_error("Expected a Date")),
    };
    let (kind, _) = numeric_value(cx, t)?;
    if !matches!(kind, "date" | "month" | "week" | "time") { return invalid_state(cx, "valueAsDate does not apply"); }
    let value = time.filter(|t| !t.is_nan()).and_then(|time| {
        if kind != "month" { return number_to_value(kind, time); }
        let mut date = number_to_value("date", time)?;
        date.truncate(date.rfind('-')?);
        Some(date)
    });
    assign_input_value(cx, t, value.unwrap_or_default())
}

fn step_value(cx: &mut JsContext, t: JsValue, a: &[JsValue], direction: f64) -> JsResult<JsValue> {
    let count = if arg(a, 0).is_undefined() { 1 } else { cx.to_int32(a[0])? };
    let (kind, number) = numeric_value(cx, t)?;
    let range = with_dom_node(cx, t, |_, h, n| {
        Ok(h.page.dom.element_data(n).and_then(|e| StepRange::of(e, kind)))
    })?;
    let Some((range, step)) = range.and_then(|r| r.step.map(|step| (r, step))) else {
        return invalid_state(cx, "The input has no allowed value step");
    };
    let value = if number.is_nan() { 0. } else { number };
    match range.step_by(value, f64::from(count) * direction, step).and_then(|next| number_to_value(kind, next)) {
        Some(next) => assign_input_value(cx, t, next),
        None => Ok(JsValue::UNDEFINED),
    }
}

fn select_all(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, h, n) = node_parts(cx, t)?;
    if supports_text_selection(&h.page.dom, n) {
        let len = text_sel_len(&h.page.dom, n);
        apply_selection(h, n, 0, len, "none");
    }
    Ok(JsValue::UNDEFINED)
}

fn set_range_text(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() || a.len() == 2 { return Err(cx.vm.type_error("setRangeText takes 1, 3 or 4 arguments")); }
    let replacement = cx.to_string(a[0])?;
    let range = if a.len() > 2 { Some((cx.to_uint32(a[1])? as usize, cx.to_uint32(a[2])? as usize)) } else { None };
    let mode = if arg(a, 3).is_undefined() { None } else { Some(cx.to_string(a[3])?) };
    let mode = mode.as_deref().unwrap_or("preserve");
    if !matches!(mode, "select" | "start" | "end" | "preserve") {
        return Err(cx.vm.type_error("Unknown selection mode"));
    }
    let done = with_dom_node(cx, t, |vm, h, n| {
        check_text_selection(vm, h, n)?;
        let (mut sel_start, mut sel_end, _) = h.attrs.text_selection.get(&n).copied().unwrap_or((0, 0, "none"));
        let (start, end) = range.unwrap_or((sel_start, sel_end));
        if start > end { return Err(h.dom_exception(vm, "IndexSizeError", "start is after end")); }
        let len = text_sel_len(&h.page.dom, n);
        let (start, end) = (start.min(len), end.min(len));
        let added = replacement.encode_utf16().count();
        let new_end = start + added;
        match mode {
            "select" => (sel_start, sel_end) = (start, new_end),
            "start" => (sel_start, sel_end) = (start, start),
            "end" => (sel_start, sel_end) = (new_end, new_end),
            _ => {
                let shift = |at: usize, inside: usize| {
                    if at > end { at - (end - start) + added } else if at > start { inside } else { at }
                };
                (sel_start, sel_end) = (shift(sel_start, start), shift(sel_end, new_end));
            }
        }
        crate::form_build::replace_text(h, n, start, end, &replacement);
        apply_selection(h, n, sel_start, sel_end, "none");
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, done)
}

// ----- select, option, textarea, output -----

pub(crate) fn option_value(dom: &Dom, option: NodeId) -> String {
    dom.get_attr(option, "value").map(str::to_owned)
        .unwrap_or_else(|| crate::form_build::collapsed(&dom.text_content(option)))
}

pub(crate) fn options_of(h: &WebHost, select: NodeId) -> Rc<[NodeId]> {
    eval_collection(h, &LiveCollection { root: select, kind: LiveCollectionKind::Options })
}

/// The selected options, in tree order: one pass however many there are.
pub(crate) fn selected_options(h: &mut WebHost, select: NodeId) -> Vec<NodeId> {
    sync_selectedness(h, select);
    options_of(h, select).iter().copied()
        .filter(|o| h.attrs.option_selected.get(o).copied().unwrap_or_else(|| h.page.dom.has_attr(*o, "selected")))
        .collect()
}

/// `select.selectedIndex`: the first selected option's index, or -1.
pub(crate) fn selected_index(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (_, h, n) = node_parts(cx, t)?;
    let first = selected_options(h, n).first().copied();
    let index = first.and_then(|first| options_of(h, n).iter().position(|&o| o == first));
    Ok(JsValue::number(index.map_or(-1., |i| i as f64)))
}

fn select_value(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    let value = selected_options(h, n).first().map(|&o| option_value(&h.page.dom, o)).unwrap_or_default();
    Ok(vm.new_string(&value))
}

/// The options picked in the `<select>` `n` changed, which its document's styles and boxes read.
fn show_selection(h: &mut WebHost, n: NodeId) {
    h.in_view_of(n, |h| (h.dirty.style, h.dirty.layout) = (true, true));
}

fn set_select_value(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let value = cx.to_string(arg(a, 0))?;
    let (_, h, n) = node_parts(cx, t)?;
    let options = options_of(h, n);
    let chosen = options.iter().copied().find(|&o| option_value(&h.page.dom, o) == *value);
    for &o in options.iter() {
        h.attrs.option_selected.insert(o, Some(o) == chosen);
    }
    record_selection(h, n);
    show_selection(h, n);
    Ok(JsValue::UNDEFINED)
}

/// `select.selectedIndex = i`.
pub(crate) fn set_selected_index(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let index = cx.to_int32(arg(a, 0))?;
    let (_, h, n) = node_parts(cx, t)?;
    for (i, o) in options_of(h, n).iter().copied().enumerate() {
        h.attrs.option_selected.insert(o, usize::try_from(index) == Ok(i));
    }
    record_selection(h, n);
    show_selection(h, n);
    Ok(JsValue::UNDEFINED)
}

fn set_select_length(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let length = cx.to_uint32(arg(a, 0))? as usize;
    let done = with_dom_node(cx, t, |vm, h, n| {
        let options = options_of(h, n);
        // HTML: lengths past 100,000 are ignored.
        if length > 100_000 && length > options.len() { return Ok(JsValue::UNDEFINED); }
        let owner = h.owner_document(n);
        for _ in options.len()..length {
            let option = h.page.dom.create_element(Namespace::Html, "option");
            h.set_owner(option, owner);
            crate::dom_bindings::insert(vm, h, n, option, None)?;
        }
        for &option in options.iter().skip(length) {
            crate::dom_bindings::detach(h, option);
        }
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, done)
}

fn set_text_content(cx: &mut JsContext, t: JsValue, text: &str) -> JsResult<()> {
    let value = cx.vm.new_string(text);
    let key = cx.vm.atoms.intern("textContent");
    let Some(obj) = t.as_obj() else { return Err(cx.vm.type_error("Illegal invocation")) };
    cx.set_prop(obj, key, value, t)?;
    Ok(())
}

fn text_of(cx: &mut JsContext, t: JsValue) -> JsResult<String> {
    let (_, h, n) = node_parts(cx, t)?;
    Ok(h.page.dom.text_content(n))
}

/// The `defaultValue` kept apart once `output.value` was set.
fn output_default(cx: &mut JsContext, t: JsValue) -> JsResult<Option<String>> {
    let (_, h, n) = node_parts(cx, t)?;
    Ok(h.attrs.output_default.get(&n).cloned())
}

fn set_output_value(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let value = cx.to_string(arg(a, 0))?;
    if output_default(cx, t)?.is_none() {
        let text = text_of(cx, t)?;
        let n = node_receiver(cx, t)?;
        with_host(cx, |_, h| { h.attrs.output_default.insert(n, text); Ok(()) })?;
    }
    set_text_content(cx, t, &value)?;
    Ok(JsValue::UNDEFINED)
}

fn set_output_default(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let value = cx.to_string(arg(a, 0))?;
    if output_default(cx, t)?.is_none() {
        set_text_content(cx, t, &value)?;
    } else {
        let n = node_receiver(cx, t)?;
        with_host(cx, |_, h| { h.attrs.output_default.insert(n, value.to_string()); Ok(()) })?;
    }
    Ok(JsValue::UNDEFINED)
}

/// Puts the `output` elements of `form` back in default mode.
pub(crate) fn reset_outputs(cx: &mut JsContext, form: NodeId) -> JsResult<()> {
    let outputs: Vec<(JsValue, String)> = with_host(cx, |vm, h| {
        let elements = eval_collection(h, &LiveCollection { root: form, kind: LiveCollectionKind::Elements });
        Ok(elements.iter().copied()
            .filter_map(|n| h.attrs.output_default.remove(&n).map(|d| (h.wrap_node(vm, n), d)))
            .collect())
    })?;
    for (element, default) in outputs { set_text_content(cx, element, &default)?; }
    Ok(())
}

// ----- meter and progress -----

fn number_attr(dom: &Dom, n: NodeId, attr: &str) -> Option<f64> {
    // HTML parsing accepts a decimal prefix, including an optional plus.
    // Input value sanitization separately requires a valid number throughout.
    let text = dom.get_attr(n, attr)?.trim_start_matches(|c: char| c.is_ascii_whitespace());
    makepad_js::value::decimal_prefix(text).filter(|v| v.is_finite())
}

/// `value`, `min`, `max`, `low`, `high`, `optimum` of a `meter`, in that order.
fn meter_values(dom: &Dom, n: NodeId) -> [f64; 6] {
    let min = number_attr(dom, n, "min").unwrap_or(0.);
    let max = number_attr(dom, n, "max").unwrap_or(1.).max(min);
    let value = number_attr(dom, n, "value").unwrap_or(0.).clamp(min, max);
    let low = number_attr(dom, n, "low").unwrap_or(min).clamp(min, max);
    let high = number_attr(dom, n, "high").unwrap_or(max).clamp(low, max);
    let optimum = number_attr(dom, n, "optimum").unwrap_or((min + max) / 2.).clamp(min, max);
    [value, min, max, low, high, optimum]
}

fn meter_get(cx: &mut JsContext, t: JsValue, slot: usize) -> JsResult<JsValue> {
    let (_, h, n) = node_parts(cx, t)?;
    Ok(JsValue::number(meter_values(&h.page.dom, n)[slot]))
}

fn set_double(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let n = cx.to_number(v)?;
    if !n.is_finite() { return Err(cx.vm.type_error("Expected a finite value")); }
    set_content_attr(cx, t, attr, Some(&makepad_js::value::number_to_string(n)))
}

/// `value`, `max` and `position` of a `progress`; an indeterminate one has position -1.
fn progress_get(cx: &mut JsContext, t: JsValue, slot: usize) -> JsResult<JsValue> {
    let (_, h, n) = node_parts(cx, t)?;
    let max = number_attr(&h.page.dom, n, "max").filter(|m| *m > 0.).unwrap_or(1.);
    let value = number_attr(&h.page.dom, n, "value").unwrap_or(0.).clamp(0., max);
    let position = if h.page.dom.has_attr(n, "value") { value / max } else { -1. };
    Ok(JsValue::number([value, max, position][slot]))
}

// ----- labels and datalists -----

fn is_labelable(dom: &Dom, n: NodeId) -> bool {
    dom.element_data(n).is_some_and(|e| {
        e.form_associated || e.ns == Namespace::Html
            && matches!(e.tag.as_str(), "button" | "input" | "meter" | "output" | "progress" | "select" | "textarea")
            && !(e.tag == "input" && input_type_name(e) == "hidden")
    })
}

fn element_by_id(dom: &Dom, scope: NodeId, id: &str) -> Option<NodeId> {
    let root = dom.subtree_root(scope);
    dom.descendants(root).find(|&n| dom.get_attr(n, "id") == Some(id))
}

fn labeled_control(dom: &Dom, label: NodeId) -> Option<NodeId> {
    match dom.get_attr(label, "for") {
        Some(id) => element_by_id(dom, label, id).filter(|&n| is_labelable(dom, n)),
        None => dom.descendants(label).find(|&n| n != label && is_labelable(dom, n)),
    }
}

pub(crate) fn labels(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    let dom = &h.page.dom;
    if !is_labelable(dom, n) { return Ok(JsValue::NULL); }
    let found: Vec<NodeId> = dom.descendants(dom.subtree_root(n))
        .filter(|&l| dom.is_element(l, Namespace::Html, "label") && labeled_control(dom, l) == Some(n))
        .collect();
    Ok(crate::collections_js::wrap_node_list(vm, h, found))
}

/// `datalist.options`: one live collection per element, kept on the element's wrapper.
fn datalist_options(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let n = node_receiver(cx, t)?;
    let slot = cx.vm.atoms.intern(OPTIONS_SLOT);
    let Some(element) = t.as_obj() else { return Err(cx.vm.type_error("Illegal invocation")) };
    if cx.vm.get_own(element, slot).is_some() { return cx.get_v(t, slot); }
    let options = with_host(cx, |vm, h| {
        let kind = LiveCollectionKind::Tag { query: "option".into(), html: true };
        Ok(wrap_collection(vm, h, LiveCollection { root: n, kind }))
    })?;
    cx.vm.define_value(element, slot, options, PropFlags::HIDDEN);
    Ok(options)
}

fn install_controls(vm: &mut Vm, h: &WebHost) {
    let input = h.bootstrap_root_proto("HTMLInputElement");
    accessor(vm, input, "value", Some(input_value), Some(set_input_value));
    accessor(vm, input, "type", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        Ok(vm.new_string(&input_kind(h, n)))
    })), Some(|cx, t, a| set_string(cx, t, "type", arg(a, 0))));
    accessor(vm, input, "valueAsNumber", Some(|cx, t, _| {
        let (kind, number) = numeric_value(cx, t)?;
        Ok(JsValue::number(if is_numeric_kind(kind) { number } else { f64::NAN }))
    }), Some(set_value_as_number));
    accessor(vm, input, "valueAsDate", Some(value_as_date), Some(set_value_as_date));
    method(vm, input, "stepUp", 0, |cx, t, a| step_value(cx, t, a, 1.));
    method(vm, input, "stepDown", 0, |cx, t, a| step_value(cx, t, a, -1.));
    accessor(vm, input, "indeterminate", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
        Ok(JsValue::from_bool(h.attrs.indeterminate.contains(&n)))
    })), Some(|cx, t, a| {
        let on = cx.vm.truthy(arg(a, 0));
        let (_, h, n) = node_parts(cx, t)?;
        if on { h.attrs.indeterminate.insert(n); } else { h.attrs.indeterminate.remove(&n); }
        h.dirty.style = true;
        Ok(JsValue::UNDEFINED)
    }));
    reflected_attrs!(vm, input, get_string, set_string; "defaultValue" => "value", "accept" => "accept", "alt" => "alt",
        "autocomplete" => "autocomplete", "dirName" => "dirname", "pattern" => "pattern",
        "formTarget" => "formtarget");
    reflected_attrs!(vm, input, get_bool, set_bool; "defaultChecked" => "checked", "multiple" => "multiple",
        "required" => "required", "formNoValidate" => "formnovalidate");
    accessor(vm, input, "size", Some(|cx, t, _| get_integer(cx, t, "size", 20, 1, i64::from(i32::MAX), false)),
        Some(|cx, t, a| {
            let size = cx.to_uint32(arg(a, 0))?;
            if size == 0 {
                return with_host(cx, |vm, h| Err(h.dom_exception(vm, "IndexSizeError", "size must be positive")));
            }
            set_content_attr(cx, t, "size", Some(&CompactStr::from(format_args!("{}", unsigned_or(size, 20)))))
        }));
    macro_rules! image_sides {
        ($($side:literal),+) => { $(accessor(vm, input, $side, Some(|cx, t, _| {
            let n = node_receiver(cx, t)?;
            if with_host(cx, |_, h| Ok(input_kind(h, n) == "image"))? { crate::media_js::img_metric(cx, t, $side) } else { Ok(JsValue::number(0.)) }
        }), Some(|cx, t, a| set_unsigned(cx, t, $side, arg(a, 0), 0)));)+ };
    }
    image_sides!("width", "height");
    accessor(vm, input, "files", Some(|cx, t, _| {
        let n = node_receiver(cx, t)?;
        with_host(cx, |vm, h| Ok(if input_kind(h, n) == "file" { crate::blob_js::input_files(vm, h, n) } else { JsValue::NULL }))
    }), Some(|cx, t, a| {
        let n = node_receiver(cx, t)?;
        if !arg(a, 0).is_nullish() && with_host(cx, |_, h| Ok(input_kind(h, n) == "file"))? {
            crate::blob_js::choose_files(cx, n, arg(a, 0))?;
        }
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, input, "list", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let dom = &h.page.dom;
        let list = dom.get_attr(n, "list").and_then(|id| element_by_id(dom, n, id))
            .filter(|&l| dom.is_element(l, Namespace::Html, "datalist"));
        Ok(list.map_or(JsValue::NULL, |l| h.wrap_node(vm, l)))
    })), None);

    for p in [input, h.bootstrap_root_proto("HTMLTextAreaElement")] {
        macro_rules! lengths {
            ($($prop:literal => $attr:literal),+) => { $(accessor(vm, p, $prop,
                Some(|cx, t, _| get_integer(cx, t, $attr, -1, 0, i64::from(i32::MAX), false)),
                Some(|cx, t, a| {
                    let n = cx.to_int32(arg(a, 0))?;
                    if n < 0 {
                        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "IndexSizeError", "A length cannot be negative")));
                    }
                    set_content_attr(cx, t, $attr, Some(&CompactStr::from(format_args!("{n}"))))
                }));)+ };
        }
        lengths!("maxLength" => "maxlength", "minLength" => "minlength");
    }

    // HTMLTextAreaElement
    let textarea = h.bootstrap_root_proto("HTMLTextAreaElement");
    accessor(vm, textarea, "type", Some(|cx, _, _| Ok(cx.vm.new_string("textarea"))), None);
    accessor(vm, textarea, "defaultValue", Some(|cx, t, _| {
        let text = text_of(cx, t)?;
        Ok(cx.vm.new_string(&text))
    }), Some(|cx, t, a| {
        let value = cx.to_string(arg(a, 0))?;
        set_text_content(cx, t, &value)?;
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, textarea, "textLength", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
        Ok(JsValue::number(control_value(&h.page.dom, n).encode_utf16().count() as f64))
    })), None);
    reflected_attrs!(vm, textarea, get_string, set_string; "autocomplete" => "autocomplete", "dirName" => "dirname",
        "placeholder" => "placeholder", "wrap" => "wrap");
    reflected_attrs!(vm, textarea, get_bool, set_bool; "required" => "required", "readOnly" => "readonly");

    // HTMLSelectElement
    let select = h.bootstrap_root_proto("HTMLSelectElement");
    accessor(vm, select, "value", Some(select_value), Some(set_select_value));
    accessor(vm, select, "type", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let multiple = h.page.dom.has_attr(n, "multiple");
        Ok(vm.new_string(if multiple { "select-multiple" } else { "select-one" }))
    })), None);
    reflected_attrs!(vm, select, get_bool, set_bool; "multiple" => "multiple", "required" => "required");
    reflected_attrs!(vm, select, get_string, set_string; "autocomplete" => "autocomplete");
    accessor(vm, select, "size", Some(|cx, t, _| get_integer(cx, t, "size", 0, 0, i64::from(i32::MAX), false)),
        Some(|cx, t, a| set_unsigned(cx, t, "size", arg(a, 0), 0)));
    accessor(vm, select, "selectedOptions", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let selected = selected_options(h, n);
        Ok(crate::collections_js::wrap_node_list(vm, h, selected))
    })), None);
    method(vm, select, "item", 1, |cx, t, a| {
        let i = cx.to_uint32(arg(a, 0))? as usize;
        let (vm, h, n) = node_parts(cx, t)?;
        Ok(options_of(h, n).get(i).map_or(JsValue::NULL, |&o| h.wrap_node(vm, o)))
    });
    method(vm, select, "namedItem", 1, |cx, t, a| {
        let name = cx.to_string(arg(a, 0))?;
        let (vm, h, n) = node_parts(cx, t)?;
        let found = options_of(h, n).iter().copied().find(|&o| {
            !name.is_empty() && (h.page.dom.get_attr(o, "id") == Some(&*name) || h.page.dom.get_attr(o, "name") == Some(&*name))
        });
        Ok(found.map_or(JsValue::NULL, |o| h.wrap_node(vm, o)))
    });

    // HTMLOptionElement
    let option = h.bootstrap_root_proto("HTMLOptionElement");
    accessor(vm, option, "value", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        Ok(vm.new_string(&option_value(&h.page.dom, n)))
    })), Some(|cx, t, a| set_string(cx, t, "value", arg(a, 0))));
    accessor(vm, option, "label", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let dom = &h.page.dom;
        Ok(match dom.get_attr(n, "label") {
            Some(label) => vm.new_string(label),
            None => vm.new_string(&crate::form_build::collapsed(&dom.text_content(n))),
        })
    })), Some(|cx, t, a| set_string(cx, t, "label", arg(a, 0))));
    accessor(vm, option, "index", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
        let index = enclosing_select(&h.page.dom, n).and_then(|s| options_of(h, s).iter().position(|&o| o == n));
        Ok(JsValue::number(index.unwrap_or(0) as f64))
    })), None);
    accessor(vm, option, "form", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let form = enclosing_select(&h.page.dom, n).and_then(|s| form_owner(&h.page.dom, h.page.doc, s));
        Ok(form.map_or(JsValue::NULL, |f| h.wrap_node(vm, f)))
    })), None);

    // HTMLOutputElement
    let output = h.bootstrap_root_proto("HTMLOutputElement");
    accessor(vm, output, "type", Some(|cx, _, _| Ok(cx.vm.new_string("output"))), None);
    accessor(vm, output, "value", Some(|cx, t, _| {
        let text = text_of(cx, t)?;
        Ok(cx.vm.new_string(&text))
    }), Some(set_output_value));
    accessor(vm, output, "defaultValue", Some(|cx, t, _| {
        let value = match output_default(cx, t)? { Some(v) => v, None => text_of(cx, t)? };
        Ok(cx.vm.new_string(&value))
    }), Some(set_output_default));

    // HTMLFieldSetElement
    accessor(vm, h.bootstrap_root_proto("HTMLFieldSetElement"), "type", Some(|cx, _, _| Ok(cx.vm.new_string("fieldset"))), None);
    reflected_attrs!(vm, h.bootstrap_root_proto("HTMLOptGroupElement"), get_bool, set_bool; "disabled" => "disabled");

    // HTMLButtonElement
    let button = h.bootstrap_root_proto("HTMLButtonElement");
    reflected_attrs!(vm, button, get_bool, set_bool; "formNoValidate" => "formnovalidate");
    reflected_attrs!(vm, button, get_string, set_string; "formTarget" => "formtarget", "value" => "value");
    accessor(vm, button, "type", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let kind = h.page.dom.element_data(n).map_or("submit", crate::form_build::button_type);
        Ok(vm.new_string(kind))
    })), Some(|cx, t, a| set_string(cx, t, "type", arg(a, 0))));
    for iface in ["HTMLButtonElement", "HTMLInputElement"] {
        let p = h.bootstrap_root_proto(iface);
        accessor(vm, p, "formAction", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
            let document = h.owner_document(n);
            let url = match h.page.dom.get_attr(n, "formaction").map(str::trim).filter(|a| !a.is_empty()) {
                Some(a) => makepad_web_net::Url::parse_with_base(a, &h.document_base(document))
                    .map_or(std::borrow::Cow::Borrowed(a), |u| u.as_str().into()),
                None => h.document_url(document).as_str().into(),
            };
            Ok(vm.new_string(&url))
        })), Some(|cx, t, a| set_string(cx, t, "formaction", arg(a, 0))));
        accessor(vm, p, "formEnctype", Some(|cx, t, _| get_keyword(cx, t, "formenctype",
            &["application/x-www-form-urlencoded", "multipart/form-data", "text/plain"], "", "application/x-www-form-urlencoded")),
            Some(|cx, t, a| set_string(cx, t, "formenctype", arg(a, 0))));
        accessor(vm, p, "formMethod", Some(|cx, t, _| get_keyword(cx, t, "formmethod", &["get", "post", "dialog"], "", "get")),
            Some(|cx, t, a| set_string(cx, t, "formmethod", arg(a, 0))));
    }

    // HTMLLinkElement preloads
    let link = h.bootstrap_root_proto("HTMLLinkElement");
    reflected_attrs!(vm, link, get_string, set_string; "imageSrcset" => "imagesrcset", "imageSizes" => "imagesizes");
    accessor(vm, link, "as", Some(|cx, t, _| get_keyword(cx, t, "as",
        &["audio", "audioworklet", "document", "embed", "fetch", "font", "frame", "iframe", "image", "json", "manifest", "object",
          "paintworklet", "report", "script", "serviceworker", "sharedworker", "style", "track", "video", "webidentity",
          "worker", "xslt"], "", "")),
        Some(|cx, t, a| set_string(cx, t, "as", arg(a, 0))));

    // HTMLAnchorElement, HTMLAreaElement
    let area = h.bootstrap_root_proto("HTMLAreaElement");
    reflected_attrs!(vm, area, get_string, set_string; "alt" => "alt", "coords" => "coords", "shape" => "shape");
    reflected_attrs!(vm, area, get_bool, set_bool; "noHref" => "nohref");

    // HTMLFormElement
    let form = h.bootstrap_root_proto("HTMLFormElement");
    reflected_attrs!(vm, form, get_bool, set_bool; "noValidate" => "novalidate");
    reflected_attrs!(vm, form, get_string, set_string; "acceptCharset" => "accept-charset", "target" => "target", "name" => "name");
    accessor(vm, form, "autocomplete", Some(|cx, t, _| get_keyword(cx, t, "autocomplete", &["on", "off"], "on", "on")),
        Some(|cx, t, a| set_string(cx, t, "autocomplete", arg(a, 0))));
    accessor(vm, form, "encoding", Some(|cx, t, _| get_keyword(cx, t, "enctype",
        &["application/x-www-form-urlencoded", "multipart/form-data", "text/plain"],
        "application/x-www-form-urlencoded", "application/x-www-form-urlencoded")),
        Some(|cx, t, a| set_string(cx, t, "enctype", arg(a, 0))));
    accessor(vm, form, "length", Some(|cx, t, _| collection_length(cx, t, LiveCollectionKind::Elements)), None);

    // HTMLLabelElement, `labels` and HTMLDataListElement
    let label = h.bootstrap_root_proto("HTMLLabelElement");
    accessor(vm, label, "control", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        Ok(labeled_control(&h.page.dom, n).map_or(JsValue::NULL, |c| h.wrap_node(vm, c)))
    })), None);
    accessor(vm, label, "form", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let form = labeled_control(&h.page.dom, n).and_then(|c| form_owner(&h.page.dom, h.page.doc, c));
        Ok(form.map_or(JsValue::NULL, |f| h.wrap_node(vm, f)))
    })), None);
    for iface in ["HTMLButtonElement", "HTMLInputElement", "HTMLMeterElement", "HTMLOutputElement",
                  "HTMLProgressElement", "HTMLSelectElement", "HTMLTextAreaElement"] {
        accessor(vm, h.bootstrap_root_proto(iface), "labels", Some(labels), None);
    }
    accessor(vm, h.bootstrap_root_proto("HTMLDataListElement"), "options", Some(datalist_options), None);

    // HTMLMeterElement and HTMLProgressElement
    let meter = h.bootstrap_root_proto("HTMLMeterElement");
    macro_rules! meter_props {
        ($($slot:literal => $name:literal),+) => { $(accessor(vm, meter, $name,
            Some(|cx, t, _| meter_get(cx, t, $slot)),
            Some(|cx, t, a| set_double(cx, t, $name, arg(a, 0))));)+ };
    }
    meter_props!(0 => "value", 1 => "min", 2 => "max", 3 => "low", 4 => "high", 5 => "optimum");
    let progress = h.bootstrap_root_proto("HTMLProgressElement");
    accessor(vm, progress, "value", Some(|cx, t, _| progress_get(cx, t, 0)),
        Some(|cx, t, a| set_double(cx, t, "value", arg(a, 0))));
    accessor(vm, progress, "max", Some(|cx, t, _| progress_get(cx, t, 1)), Some(|cx, t, a| {
        // A non-positive `max` leaves the attribute as it is.
        let n = crate::js_host::idl_num(cx, arg(a, 0), false, "max")?;
        if n <= 0. { return Ok(JsValue::UNDEFINED); }
        set_content_attr(cx, t, "max", Some(&makepad_js::value::number_to_string(n)))
    }));
    accessor(vm, progress, "position", Some(|cx, t, _| progress_get(cx, t, 2)), None);
}

// ----- tables -----

fn table_child(dom: &Dom, table: NodeId, tag: &str) -> Option<NodeId> {
    dom.children(table).find(|&c| dom.is_element(c, Namespace::Html, tag))
}

/// Puts `section` where a `caption`, `thead`, `tfoot` or `tbody` belongs in `table`.
fn place_section(vm: &mut Vm, h: &mut WebHost, table: NodeId, section: NodeId, tag: &str) -> JsResult<()> {
    let dom = &h.page.dom;
    let before = match tag {
        "caption" => dom.first_child(table),
        "thead" => dom.children(table).find(|&c| {
            dom.element_data(c).is_some_and(|e| !e.is_html("caption") && !e.is_html("colgroup"))
        }),
        "tbody" => dom.children(table).filter(|&c| dom.is_element(c, Namespace::Html, "tbody")).last()
            .and_then(|last| dom.next_sibling(last)),
        _ => None,
    };
    crate::dom_bindings::insert(vm, h, table, section, before)
}

fn create_element(h: &mut WebHost, context: NodeId, tag: &str) -> NodeId {
    let element = h.page.dom.create_element(Namespace::Html, tag);
    let owner = h.owner_document(context);
    h.set_owner(element, owner);
    element
}

/// `createCaption()`, `createTHead()`, `createTFoot()` and `createTBody()`.
fn create_section(cx: &mut JsContext, t: JsValue, tag: &str) -> JsResult<JsValue> {
    let section = with_dom_node(cx, t, |vm, h, table| {
        if tag != "tbody" {
            if let Some(existing) = table_child(&h.page.dom, table, tag) { return Ok(h.wrap_node(vm, existing)); }
        }
        let section = create_element(h, table, tag);
        place_section(vm, h, table, section, tag)?;
        Ok(h.wrap_node(vm, section))
    })?;
    mutated(cx, section)
}

fn delete_section(cx: &mut JsContext, t: JsValue, tag: &str) -> JsResult<JsValue> {
    let done = with_dom_node(cx, t, |_, h, table| {
        if let Some(existing) = table_child(&h.page.dom, table, tag) { crate::dom_bindings::detach(h, existing); }
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, done)
}

/// The `caption`, `tHead` and `tFoot` setters.
fn set_section(cx: &mut JsContext, t: JsValue, a: &[JsValue], tag: &str) -> JsResult<JsValue> {
    let value = arg(a, 0);
    let done = with_dom_node(cx, t, |vm, h, table| {
        let new = if value.is_nullish() { None } else { Some(h.node(vm, value, HostClass::Node)?) };
        if let Some(new) = new {
            let interface = |e: &makepad_web_dom::ElementData| {
                if tag == "caption" { e.is_html("caption") } else { matches!(e.tag.as_str(), "thead" | "tbody" | "tfoot") && e.ns == Namespace::Html }
            };
            if !h.page.dom.element_data(new).is_some_and(interface) {
                return Err(vm.type_error("Not a table section of this kind"));
            }
            if !h.page.dom.is_element(new, Namespace::Html, tag) {
                return Err(h.dom_exception(vm, "HierarchyRequestError", "Wrong table section"));
            }
        }
        if let Some(old) = table_child(&h.page.dom, table, tag).filter(|&old| Some(old) != new) {
            crate::dom_bindings::detach(h, old);
        }
        if let Some(new) = new { place_section(vm, h, table, new, tag)?; }
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, done)
}

/// The position of `n` in the rows or cells of `container`, or -1.
fn index_in(h: &WebHost, container: Option<NodeId>, kind: LiveCollectionKind, n: NodeId) -> JsValue {
    let index = container.and_then(|root| eval_collection(h, &LiveCollection { root, kind }).iter().position(|&x| x == n));
    JsValue::number(index.map_or(-1., |i| i as f64))
}

fn parent_among(dom: &Dom, n: NodeId, tags: &[&str]) -> Option<NodeId> {
    dom.parent(n).filter(|&p| tags.iter().any(|tag| dom.is_element(p, Namespace::Html, tag)))
}

fn install_tables(vm: &mut Vm, h: &WebHost) {
    let table = h.bootstrap_root_proto("HTMLTableElement");
    accessor(vm, table, "tBodies", Some(|cx, t, _| table_col(cx, t, LiveCollectionKind::TableBodies)), None);
    accessor(vm, table, "rows", Some(|cx, t, _| table_col(cx, t, LiveCollectionKind::TableRows)), None);
    method(vm, table, "deleteRow", 1, |cx, t, a| delete_row(cx, t, a, true));
    method(vm, table, "insertRow", 0, |cx, t, a| insert_row(cx, t, a, true));
    accessor(vm, table, "caption", Some(|cx, t, _| table_first(cx, t, "caption")),
        Some(|cx, t, a| set_section(cx, t, a, "caption")));
    accessor(vm, table, "tHead", Some(|cx, t, _| table_first(cx, t, "thead")),
        Some(|cx, t, a| set_section(cx, t, a, "thead")));
    accessor(vm, table, "tFoot", Some(|cx, t, _| table_first(cx, t, "tfoot")),
        Some(|cx, t, a| set_section(cx, t, a, "tfoot")));
    method(vm, table, "createCaption", 0, |cx, t, _| create_section(cx, t, "caption"));
    method(vm, table, "createTHead", 0, |cx, t, _| create_section(cx, t, "thead"));
    method(vm, table, "createTFoot", 0, |cx, t, _| create_section(cx, t, "tfoot"));
    method(vm, table, "createTBody", 0, |cx, t, _| create_section(cx, t, "tbody"));
    method(vm, table, "deleteCaption", 0, |cx, t, _| delete_section(cx, t, "caption"));
    method(vm, table, "deleteTHead", 0, |cx, t, _| delete_section(cx, t, "thead"));
    method(vm, table, "deleteTFoot", 0, |cx, t, _| delete_section(cx, t, "tfoot"));

    let section = h.bootstrap_root_proto("HTMLTableSectionElement");
    accessor(vm, section, "rows", Some(|cx, t, _| table_col(cx, t, LiveCollectionKind::SectionRows)), None);
    method(vm, section, "deleteRow", 1, |cx, t, a| delete_row(cx, t, a, false));
    method(vm, section, "insertRow", 0, |cx, t, a| insert_row(cx, t, a, false));

    let row = h.bootstrap_root_proto("HTMLTableRowElement");
    accessor(vm, row, "cells", Some(|cx, t, _| table_col(cx, t, LiveCollectionKind::RowCells)), None);
    method(vm, row, "deleteCell", 1, delete_cell);
    method(vm, row, "insertCell", 0, insert_cell);
    accessor(vm, row, "rowIndex", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
        let dom = &h.page.dom;
        let table = parent_among(dom, n, &["table"])
            .or_else(|| parent_among(dom, n, &["thead", "tbody", "tfoot"]).and_then(|s| parent_among(dom, s, &["table"])));
        Ok(index_in(h, table, LiveCollectionKind::TableRows, n))
    })), None);
    accessor(vm, row, "sectionRowIndex", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
        let parent = parent_among(&h.page.dom, n, &["table", "thead", "tbody", "tfoot"]);
        let kind = match parent {
            Some(p) if h.page.dom.is_element(p, Namespace::Html, "table") => LiveCollectionKind::TableRows,
            _ => LiveCollectionKind::SectionRows,
        };
        Ok(index_in(h, parent, kind, n))
    })), None);

    let cell = h.bootstrap_root_proto("HTMLTableCellElement");
    accessor(vm, cell, "cellIndex", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
        let row = parent_among(&h.page.dom, n, &["tr"]);
        Ok(index_in(h, row, LiveCollectionKind::RowCells, n))
    })), None);
    accessor(vm, cell, "colSpan", Some(|cx, t, _| get_integer(cx, t, "colspan", 1, 1, 1000, true)),
        Some(|cx, t, a| set_unsigned(cx, t, "colspan", arg(a, 0), 1)));
    accessor(vm, cell, "rowSpan", Some(|cx, t, _| get_integer(cx, t, "rowspan", 1, 0, 65534, true)),
        Some(|cx, t, a| set_unsigned(cx, t, "rowspan", arg(a, 0), 1)));
    accessor(vm, cell, "scope", Some(|cx, t, _| get_keyword(cx, t, "scope", &["row", "col", "rowgroup", "colgroup"], "", "")),
        Some(|cx, t, a| set_string(cx, t, "scope", arg(a, 0))));
    reflected_attrs!(vm, cell, get_string, set_string; "headers" => "headers", "abbr" => "abbr");
    let col = h.bootstrap_root_proto("HTMLTableColElement");
    accessor(vm, col, "span", Some(|cx, t, _| get_integer(cx, t, "span", 1, 1, 1000, true)),
        Some(|cx, t, a| set_unsigned(cx, t, "span", arg(a, 0), 1)));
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
